---
status: accepted
amends: [33, 54, 55, 93, 102, 108, 137, 138]
summary: >-
  Discovery, /openapi.json, the /mcp list_verbs tool and shape's verbs list a verb only to a caller
  its policy admits for read or execute, or to its owner. A bad credential gets 401, and responses
  Vary on the identity headers. A caller invoking an unlisted verb is still refused 401/403, never
  told it is absent, which reverses ADR-0138 P4. No feature token.
---
# ADR-0139 — Discovery lists only the verbs a caller may read or invoke (restactd#834)

Amended by [ADR-0206](0206-verb-meta-body-and-head.md): `meta` is no longer a fuller descriptor than discovery's: its `verb` equals the entry's, and a data property's `default` and `acl` are read at `…:verb/props` (amended 2026-12-19).

**Status.** Proposed 2026-11-02; accepted 2026-11-03, with the reversal of ADR-0138 P4 (D8), the Standard text with its two registry rows, and the WIT comment. **Origin.** restactd#834; the spec side is restact/restact#47.
ADR-0108 made verbs private by default and left listing open ("Filtering discovery by policy is not
decided here"). **Feature token:** none (D9).

**What this ADR amends**

- [ADR-0054](0054-discovery-advertised-openapi.md) §2: the document is computed for the caller and
  reveals no more than the caller's discovery. [ADR-0055](0055-operator-supplied-openapi-base.md):
  a verb the caller may not see merges as not deployed (D7).
- [ADR-0093](0093-remote-mcp-facet.md) D4: `list_verbs` returns the caller's inventory; `tools/list`
  stays identical for every caller.
- [ADR-0102](0102-verb-description-on-deploy-and-in-discovery.md), [ADR-0137](0137-verb-schemas.md):
  a description and schemas reach every caller who may see the verb, no longer every caller.
- [ADR-0108](0108-verbs-private-by-default.md) D1, D7 and Consequences: discovery is filtered.
  [ADR-0033](0033-object-capability-shape-and-set-at.md): `shape`'s `verbs` are filtered too (D4).
- [ADR-0138](0138-verb-not-deployed-error.md) P4, D4 and Residual risk: an unlisted verb is refused,
  never answered as absent (D8).

**Standard changes**, each needing a maintainer's approval: the draft text under "Standard text",
including the reversal of the §Resolution sentence that restact/restact#35 added; two rows of
`registries/feature-tokens.md`; and the doc comment on `object-shape.verbs` in `wit/object.wit` and
its copies (ADR-0116). The x-restact schema is unchanged.

## Context

- **Every surface lists every verb.** `discovery.rs`'s handler takes no credential and maps
  `state.exec.descriptors()` through `verb_descriptor_redacted`; `openapi_doc.rs` and the facet's
  `list_verbs` do the same. Inside a verb, `shape`/`shape-at` fill `verbs` from
  `Registry::resolvable_verbs`, "regardless of execute policy".
- **What a caller learns.** For every verb: route, kind, binding, capabilities, call graph,
  `runsAs`, `invoker`, `produces`, description, schemas and data-property names. Since ADR-0108 most
  verbs on an authenticated host are owner-only, yet all are listed to anonymous callers. Elsewhere
  `…/meta` (then the full descriptor, now the entry's plus named members, ADR-0206) is gated by `read`, invocation by `execute`, policy writes by owner.
- **A route can be confirmed by name today.** `OPTIONS` takes no principal (a CORS preflight carries
  no credential). An invocation is refused `401`/`403` rather than answered `404 verb-not-deployed`.
  A `meta` read is refused rather than `404`. The deploy-time function-purity check names a deployed
  action callee, and a call-graph edge's `kind` is resolved against the registry. None of these
  enumerates: each needs the route first.
- **ADR-0138 P4**, now in the draft's §Resolution through restact/restact#35: a server that
  withholds a deployed verb from a caller's discovery "MUST answer that caller's invocations of it,
  direct or composed, as for an absent verb". The reference host withheld none, so it never applied.

## Decisions

### D1 — Who sees a verb

A verb is listed to a principal when its policy admits that principal for `read` or `execute`, or
the principal is its owner: `allows(Read) || allows(Execute) || allows(Manage)`, evaluated with the
live `ExecutorReaders` resolver for the principal the request authenticated as.

- **Why read or execute.** A reader can already fetch `meta`, a superset of the discovery entry. An
  executor needs the entry to call the verb. `runsAs` (ADR-0044), `invoker` (ADR-0084) and the call
  graph tell a caller what its authority will be used for. This is the smallest set that serves both.
  It is wider than the draft's `$verbs` (execute only), which is a link map, not a descriptor.
- **Owners** always see their own verbs, even after setting `read` and `execute` to nothing.
  **Operators** get no bypass, as on `meta`.
- **Anonymous** callers see what policy admits. On an anonymous-open host the anonymous principal
  owns every uploaded verb (ADR-0108 D6), and seeds and the native demo verbs use
  `Policy::default_for("anonymous")`, so nothing changes there.
- **Delegated tokens** (ADR-0109) see their subject's list: listing is a `GET` that performs no act,
  so `deny_change` and `deny_surface` do not apply, and the actor sees no more than it can reach.
- **Path-scoped sub-tokens** (ADR-0092) get `verbs: []` and the full `service` object. Their
  authority reaches no verb route.
- **Paused** verbs (ADR-0111 D4) are unaffected; pausing changes hook firing only. **A shadowed
  native and its upload** at one route are two entries, each decided on its own policy.
- **`readers:<path>`** is decided per request, so a revoked read takes effect at the next one. A store
  error hides the verb (fail closed, like the execute gate). A request evaluates each distinct
  `readers:` path once, so its store reads are bounded by the number of distinct paths.

One predicate, `Policy::visible_to(&Principal, &dyn ReadersResolver) -> bool` in `policy.rs`, serves
all four surfaces. It returns `false` for a sub-token. `VerbInfo` gains a `policy` field filled from
the same registry read as the rest of the entry. A descriptor and its policy therefore always come
from the same deploy.

**Threat model.** A request picks its identity only through the identity chain, and it learns only
verbs that identity could already read or invoke. A malicious deployer can list its own verb to
everyone and declare edges naming other verbs (D3). Stored data takes part only through a
`readers:` matcher, and whoever may change that object's ACL can already change who invokes the
verb. No capability is added, and run-as-caller is untouched.

### D2 — Authentication

Both handlers call `crate::authenticate_in_span(&state, &headers)` (`edge_auth.rs`). That is the helper
every new call site must use, pinned by `spans_tests.rs`. `grants.rs` and `registrations.rs` call it
the same way. No credential is the anonymous caller. A credential that fails (bad or expired HS256,
failed OIDC, a refused trusted-header subject, a delegated token where delegation is not advertised)
returns that helper's `401` unchanged. The `service` object is the same for every principal. The
router-level layer that marks delegation as recognised already covers both routes. The handlers
gain a `HeaderMap` argument and return `Response`, so their route lines in `server/router.rs` do not change.

### D3 — What a listed entry carries

The redacted descriptor, unchanged.

- **Call-graph edges** stay, kinds included, even to callees the caller may not see. The edges are
  the listed verb's own declaration, and they tell a run-as-caller caller where its authority goes.
  Dropping them would misstate the verb, and masking a hidden function as an action would mislabel
  it. `OPTIONS` already confirms a named callee's kind.
- **`dataProperties`** stay as today (names, `default` and `acl` redacted): the verb's contract.
- **Definition paths.** Under `strict` or `auto-create`, a listed verb's literal route shows that its
  anchor exists. There the deployer owns the anchor, and making the verb visible is its choice.

### D4 — The verb tier's `shape`

`shape`/`shape-at` list every name `resolvable_verbs` finds. That covers every root-level verb and
every verb on the object's ancestry, whatever the policy. A verb that can read one object can
enumerate them, so D1 would mean nothing to anyone who may deploy.

`verbs` lists a name only when the verb that resolves for it at the concrete path (the most specific
one, as invocation picks) is visible (D1) to the frame's principal: the runs-as-caller principal, or
the owner under `runs_as=owner`. That is the principal `properties` and `children` are already
filtered for. A new `Registry::visible_resolvable_verbs(path, principal, readers)` in `registry.rs`
holds the logic, so `wasm_exec/data.rs` changes one call. The filter runs wherever the verb runs,
against the same registry and store as the rest of `shape`. Wasm, JavaScript and Python share the
host import, so no runner code changes.

### D5 — Caching

- **`Vary`** goes on every `200`, `304` and `401` from both endpoints, appended to any a CORS layer
  sets. It names `Authorization`, the OIDC header when configured to another name, and each
  configured trusted identity, roles, scopes and groups header (`state.trusted_headers`).
- (ADR-0191 amends this for discovery: the anonymous document carries `Cache-Control: no-cache` too, as it holds per-caller markers.)
- **`Cache-Control: private, no-cache`** goes on a response computed for a non-anonymous principal.
  That is the function-response rule (draft §Invocation, `invoke.rs` MOD-S1). A cache in front of an
  identity proxy never sees the header the proxy adds, so `Vary` alone cannot key it. The anonymous
  response is the same for every anonymous caller and stays cacheable.
- **`/openapi.json`'s strong `ETag`** stays a content hash, now over the caller's filtered and merged
  body, compared after filtering, so a tag from one view never matches another. No discovery `ETag`
  is added; a client cache of discovery (#511) keys on the credential.

### D6 — The `/mcp` facet

`list_verbs` takes the principal `call_tool_impl` has already authenticated and uses the same
filter; sub-tokens are refused before it, as today, and a delegated token gets the subject's view, as in discovery
([ADR-0188](0188-mcp-facet-admits-delegated-tokens.md) D4). `tools/list` stays fixed and
identical for every caller (ADR-0093 D4). The tool description becomes: "Lists the verbs you may read
or invoke: each one's route, kind (function/action) and descriptor, as GET /.well-known/restact
returns them to you, as data." `invoke_verb` keeps unfiltered kind resolution, so a hidden verb gets
the HTTP plane's `401`/`403` (D8).

### D7 — The operator base (`RESTACT_OPENAPI_SPEC`)

A verb the caller may not see merges as one that is not deployed. It gets no generated operation, no
live `x-restact-verb` over an operator operation at its path, and no components. The operator's own
paths pass through as authored for every caller, which is what ADR-0055 already does for an
undeployed verb. A hidden verb's documented path is therefore byte-identical to an undeployed one.
An operator who documents a private verb in the base has published that documentation.

### D8 — Invoking a verb the caller cannot see

Unchanged: the execute gate answers `401`/`403` (ADR-0138 H7). A server never answers a deployed
verb as absent because the caller cannot see it. This reverses ADR-0138 P4 and the §Resolution
sentence it added.

1. **Guards would fail open.** ADR-0138's optional-call pattern treats only `verb-not-deployed` as
   absence. Under P4 a guard born private (the ADR-0108 default) is hidden from everyone but its
   owner. A composing verb running as bob would get `verb-not-deployed` and skip the guard, while
   the owner, testing as themself, sees it work. With the refusal kept, bob gets `403` and the call
   fails closed.
2. **Less authority would buy more access.** Under P4 a caller could turn a guard it fails into an
   absent one by dropping its credential or a role.
3. **`verb-not-deployed` keeps its exact meaning**, which callers relying on ADR-0138 D3 depend on.
4. **P4 cannot hide existence here.** `OPTIONS`, `meta`, the purity check and edge kinds all confirm
   a route by name. Hiding `OPTIONS` would break cross-origin preflights for private verbs.
5. **A missing or expired credential gets `401`**, which tells a client to authenticate, not `404`,
   which tells it to deploy.

The cost: a caller who guesses a route can confirm a verb is deployed there. Discovery stops
enumeration, not confirmation. A route is not a secret; the policy protects the verb. The draft
gains a Security bullet that says so.

### D9 — No feature token

This is the authorization rule for an existing surface, not a new optional feature, so it departs
from the optional-and-advertised convention on purpose. A client could not act on a token: under D8,
"not listed" never means "not deployed" on any server. An optional rule would let a server keep
disclosing private verbs, and there are no deployments to keep compatible. The conformance checks
are `Must` inside `authz_checks`, which skips without `RESTACT_TOKEN_ALICE`/`_BOB`. Both endpoints
exist on every host, so there is no off-switch or `501` path.

### D10 — Both backends, every store

Discovery, `/openapi.json` and the facet run in the parent process on both backends.
`ProcessExecutor::descriptors`, `verb_policy` and `readers_can_read` delegate to the parent's
registry and store (`process_exec.rs`). `shape` runs where the verb runs and reads the same registry
and store as its `properties` and `children`. `readers:` decisions go through the store abstraction,
which Mem, Fs and PostgreSQL already answer alike. Every test cell below runs on both backends.

## Standard text

For restact/restact#47, against the draft on `main`:

1. **§Discovery**, first paragraph: "and the available verbs" becomes "and the verbs available to
   the caller". After the bullet list, a new paragraph:
   > **Per-caller listing.** The `verbs` array lists a verb only when its policy admits the caller
   > for `read` or `execute`, or the caller is its owner ({{authz}}), decided against current state.
   > A server authenticates a discovery request as it does any other request: with no credential the
   > caller is anonymous, and a credential that fails verification is refused with `401`. A path-scoped
   > sub-token ({{path-scoped-tokens}}) is listed no verbs. The `service` object does not depend on
   > the caller. A server MUST NOT let a shared cache replay the document to a different caller: it
   > marks a response computed for an authenticated caller `Cache-Control: private`, and every
   > response `Vary` with the request header fields it reads identity from (at least
   > `Authorization`). A verb missing from the document may still be deployed: a client MUST NOT
   > infer from its absence that none is ({{resolution}}).
2. **§Discovery**, OpenAPI paragraph: "The document MUST NOT reveal more than the unauthenticated
   discovery document does." becomes "The document is computed for the caller under the same
   authentication and caching rules, and MUST NOT reveal more about deployed verbs than that
   caller's discovery document does."
3. **§Discovery**, last paragraph: "the service-level manifest (and MAY be cached)" becomes "the
   service-level manifest and the caller's verb listing (and MAY be cached, as above)".
4. **§Resolution**: "A server that withholds a deployed verb from a caller (for example, omits it
   from that caller's discovery document) MUST answer that caller's invocations of it, direct or
   composed, as for an absent verb." becomes "Whether a verb is listed in a caller's discovery
   document ({{discovery}}) does not affect resolution: a server MUST NOT answer an invocation of a
   deployed verb, direct or composed, as for an absent verb because the caller may not see it."
5. **§Security Considerations**, "Optional calls": "A guard must be executable by every caller it
   guards (an execute refusal fails closed, a withheld verb looks absent)," becomes "A guard must be
   executable by every caller it guards (an execute refusal fails closed),".
6. **§Security Considerations**, "Existence of unreadable objects": "the discovery document lists
   each verb's definition path ({{discovery}}), so an object with a verb bound to it is known to
   exist" becomes "the discovery document lists the definition path of each verb the caller may see
   ({{discovery}}), so an object with such a verb bound to it is known to that caller to exist".
7. **§Security Considerations**, a new bullet: "**Verb routes are not secrets.** Discovery lists only
   the verbs a caller may see, but a caller who names a route can still learn whether a verb is
   deployed there: `OPTIONS` answers without credentials, and an invocation is refused rather than
   answered as absent ({{resolution}}). A verb is protected by its policy, not by its name."
8. **§Verb declaration**: "A description is disclosed wherever discovery is, including to
   unauthenticated callers," and "Schemas are disclosed wherever discovery is, including to
   unauthenticated callers," each become "… wherever discovery is, to every caller who may see the
   verb ({{discovery}}),". "The born policy governs who may invoke the verb and read its properties
   ({{verb-properties}}); it does not by itself withdraw the verb from discovery." becomes "The born
   policy governs who may invoke the verb, read its properties ({{verb-properties}}) and see it in
   discovery ({{discovery}})."
9. **Object capability, `shape`**: "(verb names follow the public discovery document)" becomes
   "(verb names follow the runs-as-caller principal's discovery listing ({{discovery}}))".
10. **Registry.** The `verb-private-default` row drops "Discovery still lists the verb." The
    `mcp-facet` row's "`list_verbs` (the discovery document's verb inventory as data)" becomes
    "`list_verbs` (the caller's discovery inventory as data)".
11. **WIT** (this repo, ADR-0116): `object-shape.verbs`'s "Listed regardless of execute policy,
    mirroring the public discovery document." becomes "Listed only when the frame's principal may
    read or invoke the verb, as in that principal's discovery document." This applies in `wit/`,
    `host/wit/` and `sdk/rust/wit/`; regenerate the two runners' `bindings.rs`. No appendix change.

## Alternatives considered

- **Execute only (the `$verbs` rule).** A reader who may fetch `meta`, such as an auditor gated by
  `readers:`, could not find the verb. **Read only.** An executor without `read` could not learn the
  inputs or the caller-protection fields.
- **Also hide verbs bound to objects the caller cannot read.** This breaks drop-box verbs (public
  `execute` on a private inbox) and makes visibility depend on two policies.
- **Drop or mask edges to hidden callees.** It misstates what the verb does with the caller's
  authority, for a name `OPTIONS` confirms anyway.
- **`403` or the anonymous view for a sub-token.** A `403` would hide the `service` object from it,
  and the anonymous view describes a different credential.
- **An operator bypass.** No other verb surface has one, and no operator task needs an inventory.
- **Weaken or drop `/openapi.json`'s `ETag`.** Not needed: the strong tag is already per body.
  **`Vary` without `Cache-Control: private`** fails behind an identity proxy (D5).
- **Drop the operator's base paths for hidden verbs.** Dropping them for hidden verbs only would set
  hidden apart from undeployed; dropping them for undeployed ones too would break ADR-0055.
- **A per-caller `tools/list`** breaks ADR-0093 D4 and MCP's rule against per-connection tool lists.
  **A `discovery-filtered` token**: see D9.
- **A2, keep P4.** An unlisted verb would be answered as absent. The delta: where direct invocation,
  accessor dispatch and composition refuse execute, also test D1, and when the verb is not visible
  answer `404 verb-not-deployed` (composed: `verb-not-deployed`). A hidden verb's `meta`, `code` and
  `policy` reads would answer `404 not-found`. `OPTIONS` would be left alone, since it is not an
  invocation. Every refusal cell whose caller cannot see the verb flips, including
  `born_private_fresh_upload_is_owner_only` and `AUTHZ/BORN-PRIVATE`. Lost for D8's five reasons.
  It stays available if P4 is kept: step 4 then adds the delta, and D8's tests flip.

## Consequences

- On an authenticated host, anonymous discovery shrinks to the public verbs. A client sends its
  credential to see its own verbs; `restact` and the bridge already send it. The built-in site
  fetches discovery without one and shows the anonymous view.
- A wrong or expired credential now fails discovery with `401`, where it used to get the anonymous
  view: `restact discover`, the bridge's `tools/list` (#460 decides how the bridge reports it) and
  the plugin scripts.
- Each request evaluates one policy per verb, plus a store read per distinct `readers:` path. On
  PostgreSQL that adds latency in proportion to those paths.
- `verb-not-deployed` keeps meaning "nothing is deployed there".
- The bridge fetches `/openapi.json` anonymously, by design, so its cached document never holds one
  caller's view. It loses generated operations for private verbs, but declared schemas reach tools
  from authenticated discovery first (ADR-0137 D8).

## Channel reach

- **HTTP API**: filtered listing, `Vary`/`private`, `401` on a bad credential.
- **Host `/mcp` facet**: `list_verbs` filtered; `tools/list` unchanged.
- **`restact mcp` bridge**: `tools/list` is built from discovery fetched with the request's bearer,
  so the catalog becomes per caller. `refresh_catalog` writes one shared `catalog` and `list_tools`
  reads it back, so under per-request bearer passthrough two concurrent callers could each be served
  the other's catalog. Step 6 builds each response from the catalog fetched with that request's
  credential and keys any shared snapshot by a credential fingerprint. `call_tool` stays safe: the
  host authorizes each call with the caller's bearer, and a route's kind is the same for everyone.
- **`plugins/` skills**: the cheat-sheets change (step 8). `verify-discovery.sh` checks structure
  anonymously and needs no change.

## Residual risk

- **Confirmation by name** stays (D8, Standard text 7). **A listed verb names its hidden callees**
  and, in coupled modes, its anchor (D3), by its deployer's choice.
- **Noncompliant caches.** A cache that ignores both `Vary` and `private` can still mix views.
- **Timing.** Response time grows with the verbs using `readers:` matchers, like the draft's existing
  timing note. **Across PostgreSQL nodes** a node lists from its own registry, as it resolves.

## Testing

Tests come first, on both backends, using public surfaces so they compile today and fail on
assertion. Principals, on an HS256 host unless noted: anonymous; bob (another user); alice (owner),
also with `read` and `execute` both empty; carol, admitted by `readers:<alice's object>`, then
revoked; dave, execute-only; erin, read-only; a sub-token minted by alice; a delegated token on
alice's grant, read-only and write; an operator who is not the owner; a bad-signature token, an
expired token and, in the OIDC leg, an invalid OIDC token; and an anonymous-open host.

Checks:
1. **Discovery.** Each principal's `verbs` set. `service` is byte-identical across principals. Bad
   credentials get `401`. A sub-token gets `[]`. The open host lists everything.
2. **`/openapi.json`.** Paths match the principal's discovery routes. Alice's and anonymous's
   `ETag`s differ. Alice's tag sent anonymously gets `200`; her own gets `304`.
3. **Headers.** `Vary` includes `Authorization` on every `200`, `304` and `401` from both endpoints,
   and the trusted headers when configured, with CORS's `Vary` still present. `private` is on
   alice's response and absent on anonymous's.
4. **Base merge.** A base documenting alice's private verb gives anonymous the same path item as a
   host without the verb, and gives alice the live `x-restact-verb`.
5. **Facet.** `list_verbs` as bob omits alice's verb; as alice it includes it. `tools/list` is
   identical for both. `invoke_verb` as bob gets the HTTP `403`.
6. **Edges.** Alice's public verb with an edge to her private one shows bob the edge and its kind.
7. **Shape** (Wasm `obj-probe`, JS, Python). Run by bob it lists only what bob sees; run by alice it
   lists all; a `runs_as=owner` frame lists the owner's view.
8. **Invocation (D8).** Bob gets `403` and anonymous `401`, never `verb-not-deployed`, and bob's
   composed call gets a refusal. **9. Shadowing and pausing.** A native and its upload are each
   decided on their own policy; a paused verb lists like an unpaused one.

Where:
- **cargo**: a new `host/src/discovery/visibility_tests.rs`, declared from `discovery.rs` by a
  plain `#[cfg(test)] mod visibility_tests;`, covers 1–6 and 8–9,
  plus a `ProcessExecutor` cell that `descriptors()` carries the parent's policy. Flip the last block
  of `http_tests.rs::born_private_fresh_upload_is_owner_only`.
- **black box**: new cells in the existing `scripts/auth-test.sh`, which already runs an HS256 host
  and a trusted-header restart. They cover 1–3, 7 through the runners, and a base-merge leg, on both
  backends (`RESTACT_ISOLATION=process` for the second pass). No new suite, lane or `Makefile` target.
- **conformance** (`authz_checks`): `Must` checks `DISCOVERY/FILTERED`, `DISCOVERY/EXEC-ONLY`,
  `DISCOVERY/BADTOKEN-401`, `DISCOVERY/VARY` and `DISCOVERY/HIDDEN-INVOKE-403`; `Optional` checks
  `OPENAPI/FILTERED` (`openapi-document`), `DISCOVERY/READERS` (`readers-matchers`) and
  `DISCOVERY/SUBTOKEN-EMPTY` (`path-scoped-tokens`). Flip `AUTHZ/BORN-PRIVATE`'s last assertion and
  add the new ids to the no-token skip list.
- **bridge**: an `m4-transport.sh` cell in which concurrent `tools/list` calls as alice and as bob
  through one HTTP bridge never return the other's private tool.

## Implementation plan

Each step's brief carries the CLAUDE.md context-hygiene block. Steps 2 and 3 run in parallel.

1. **Approval** (orchestrator): the maintainer accepts this ADR, the Standard text (a restact/restact PR for
   #47), the registry rows and the WIT comment.
2. **Host and conformance tests** (test-engineer): the cargo cells, the `http_tests.rs` flip and the
   conformance checks. Done when each fails for the right reason on today's host.
3. **Black-box tests** (test-engineer): the `auth-test.sh` cells and the `m4-transport.sh` cell. Done when they fail on today's host and `SKIP` without a runner.
4. **Host** (host-engineer), in `host/src/`: `policy.rs` (`visible_to`); `registry.rs`
   (`VerbInfo.policy` in both constructors, `visible_resolvable_verbs`); `discovery.rs` (auth, the
   filter, the header helper, its two `VerbInfo` test literals, the `mod` line); `openapi_doc.rs`
   (auth, filtered paths and merge, headers on `200` and `304`); `mcp_facet.rs`
   (`list_verbs(&principal)`, the description). Done when 2 and 3's host cells pass unweakened under
   `cargo clippy -p restactd --lib --bins --tests -- -D warnings`, `cargo test -p restactd`,
   `./scripts/conformance-test.sh`, `./scripts/auth-test.sh`,
   `./scripts/spike-smoke.sh`, `./scripts/native-test.sh` and `make check-c4`.
5. **Shape** (host-engineer): the one call in `wasm_exec/data.rs`, the WIT comment in three copies
   and the regenerated runner bindings, then `make check-host-wit`.
6. **Bridge** (mcp-engineer): the per-request catalog in `cli/src/mcp/bridge.rs`. It lands before or
   with step 4.
7. **Review** (code-reviewer): D1–D8, D10 parity, test quality.
8. **Docs** (docs-keeper, same PR): every page that says discovery lists every verb, among them
   `docs/concepts/discovery.md`, `docs/http-api.md`, `docs/guides/ai-agents.md`,
   `docs/architecture/subsystems/{discovery-gated-features,mcp-bridge}.md`, `CLAUDE.md` and the
   `restact-http-basics` skill; then
   `make plugins-sync`, the re-bless, `make plugins-check` and `make adr-check`.

An existing test that breaks under step 4 is changed only where its premise was "listed to every
caller", with a comment citing this ADR.

## References

restactd#834, #460, #511; restact/restact#47, #35; ADR-0033, ADR-0044, ADR-0054, ADR-0055,
ADR-0084, ADR-0092, ADR-0093, ADR-0102, ADR-0108, ADR-0109, ADR-0111, ADR-0116, ADR-0137, ADR-0138.
Code in `host/src/`: `discovery.rs`, `openapi_doc.rs`, `mcp_facet.rs`, `registry.rs`, `policy.rs`,
`executors.rs` (`ExecutorReaders`), `process_exec.rs`, `wasm_exec/data.rs` (`shape`), `edge_auth.rs`
(`authenticate_in_span`), `invoke.rs` (MOD-S1); `cli/src/mcp/bridge.rs` (`refresh_catalog`,
`list_tools`); `conformance/src/main.rs` (`authz_checks`).
