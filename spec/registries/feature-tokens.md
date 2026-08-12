# REST/ACT Feature Tokens registry

A *feature token* names an independently-advertised OPTIONAL feature. A conformant server publishes
the tokens it supports in the `service.features` array of its discovery document (draft
§Conformance, §Discovery; [ADR-0015](../decisions/0015-conformance-minimal-core.md)), and a client
**MUST NOT assume a feature the server has not advertised** — a token is the only sanctioned way to
learn that an optional behavior is present. This registry is the list of defined tokens; the
`featureToken` enum in [`../../openapi/x-restact-extension.schema.json`](../../openapi/x-restact-extension.schema.json)
is its machine-readable mirror.

- Registration policy: **Specification Required** (see [`README.md`](README.md)).
- A token is a lower-kebab-case string. Names are permanent: a token MUST NOT be reused for a
  different meaning, and a feature whose contract changes incompatibly takes a NEW token rather than
  redefining an existing one (the rule draft §wit-contract states for capability interfaces, applied
  to every optional feature).
- One token names one independently-observable behavior. Where a capability interface cannot **link**
  on a server that lacks a method, that method takes its own token even though it belongs to an
  already-tokened interface — a client must be able to gate *deployment*, not merely use, on it
  (the `object-cas` / `object-binary` / `verb-object-query` / `object-self-path` precedent).
- Status follows the sibling registries' convention: **`provisional`** = defined and in service
  (the reference host advertises it under its stated conditions); **`reserved`** = the name is held
  by a specification but is not in service on the reference host. Both are draft-era states; on
  publication the surviving entries become the initial IANA registry contents.

## Registered tokens

| Token | What a client may rely on when it is advertised | Status | Reference |
|---|---|---|---|
| `data-plane` | Object data is readable and writable as a plain noun (`GET`/`PUT`/`DELETE /v1/<obj>`), independent of any verb. | provisional | draft §Object data |
| `code-management` | A verb's program and properties are manageable over HTTP (`PUT …:verb/code`, the verb-property plane). | provisional | draft §Verb properties, §Verb declaration |
| `source-languages` | At least one non-`application/wasm` source language is accepted on upload; the accepted set is in discovery. | provisional | draft §Verb code; [`source-languages.md`](source-languages.md) |
| `composition` | A verb may invoke another verb through the `compose` capability, under a declared call graph and one shared budget. | provisional | draft §Composition; [ADR-0009](../decisions/0009-layered-capability-interfaces.md) |
| `compose-patterns` | The declared call graph additionally accepts the `*:<verbName>` pattern form (a dynamic edge fixed by verb name, not by object path). | provisional | draft §Composition rule 1; [ADR-0043](../decisions/0043-compose-call-patterns.md) |
| `object-data-access` | A verb may reach the `object` capability — read/write the declared data properties of the object it is bound to, ACL- and scope-aware. | provisional | draft §Object Data Access; [ADR-0023](../decisions/0023-object-data-capability.md) |
| `object-cas` | The `object` capability additionally exposes `set-at-if`: write a property iff its current committed value equals an expected value, atomic under the object write lock, `precondition-failed` on mismatch. | provisional | draft §Consistency; [ADR-0061](../decisions/0061-atomic-conditional-writes-and-cas.md) |
| `object-binary` | The `object` capability additionally exposes `get-bytes`/`get-bytes-at`: a verb may read a stored binary (blob) object value. | provisional | [ADR-0053](../decisions/0053-data-plane-enablers-query-negotiation-binary.md) |
| `verb-object-query` | The `object` capability additionally exposes `query`: one ordered, prefix-scoped, ACL-filtered, keyset-paginated page of objects per host crossing, under a host-enforced per-call page cap. | provisional | draft §Object Data Access; [ADR-0071](../decisions/0071-verb-object-query.md) |
| `object-self-path` | The `object` capability additionally exposes `path`: the CONCRETE path of the object the verb was invoked on (never the deployed route pattern); `none` for an unbound verb or a withheld grant. | provisional | draft §Object Data Access; [ADR-0080](../decisions/0080-verb-self-path.md) |
| `caller-identity` | A verb may import the ambient `identity` interface and read its runs-as-caller principal (`subject`/`is-anonymous`/`roles`/`scopes`/`claim`). | provisional | draft §Caller Identity; [ADR-0027](../decisions/0027-caller-identity-capability.md) |
| `caller-groups` | The `identity` interface additionally exposes `groups()`, the set the `group:` policy matcher consults. | provisional | [ADR-0027 addendum](../decisions/0027-caller-identity-capability.md) |
| `identity-invoker` | The `identity` interface additionally exposes `invoker()`: the frame originator of an authority-switched invocation, deny-by-default and readable only by a verb deployed with the `?invoker=1` grant (descriptor-visible as `invoker: true`). | provisional | draft §Caller Identity; [ADR-0084](../decisions/0084-identity-invoker.md) |
| `data-properties` | An object may **declare** named data properties (scope, `final`, per-property read/write ACLs, default). | provisional | draft §Declared Data Properties; [ADR-0020](../decisions/0020-declared-data-properties.md) |
| `property-inheritance` | A declared property may opt into per-property value inheritance up the path hierarchy (`inherit: true`), with a stored value shadowing an inherited one. | provisional | [ADR-0031](../decisions/0031-object-policy-inheritance-accessors.md) |
| `object-policy` | An object carries a canonical `$policy` record governing read/write/delete/manage on that object. | provisional | draft §Authorization policy; [ADR-0031](../decisions/0031-object-policy-inheritance-accessors.md) |
| `object-policy-read` | The manage-gated policy read-back channel `GET /v1/<obj>?meta=policy` (and its `raw=1` view) is available. | provisional | draft §Native representation; [ADR-0031](../decisions/0031-object-policy-inheritance-accessors.md) |
| `object-policy-inheritance` | `$policy` accepts `inherit: true`, making the object a **governing anchor** whose policy governs every descendant absolutely, with the creation and descendant-policy-management rules that protect the tree. | provisional | draft §Prefix-inherited object policy; [ADR-0062](../decisions/0062-prefix-inherited-object-policy.md) |
| `governed-creation` | Creating an object requires either a governing anchor over its path or an explicit `$policy` carried by the creating write itself; a write satisfying neither is refused `403`. Available only alongside `object-policy-inheritance`. A client that creates-then-sets-policy in two requests MUST merge them into one when this is advertised. | provisional | draft §Prefix-inherited object policy; [ADR-0085](../decisions/0085-governed-creation-gate.md) |
| `prop-matchers` | Policy subject matchers additionally accept the per-instance `prop:<name>` form (admit the subject named by the instance's own property value). | provisional | draft §Authorization policy; [ADR-0042](../decisions/0042-per-instance-prop-matcher.md) |
| `runs-as-owner` | The deploy-time, callee-side `runs_as=owner` opt-in is available: the verb executes with its owner's attenuated authority, the execute policy is still checked against the real caller, cost still lands on the real caller, and the descriptor advertises the switch. | provisional | draft §Execution identity; [ADR-0044](../decisions/0044-runs-as-owner.md) |
| `object-listing` | The object collection listing `GET /v1` is available (paginated enumeration of readable objects under a prefix). | provisional | draft §Object collection listing; [ADR-0028](../decisions/0028-object-collection-listing.md) |
| `object-query` | The listing additionally accepts `filter=` / `read_mask=` on the HTTP plane. Distinct from `verb-object-query`, which names the verb-tier binding. | provisional | draft §Object collection listing; [ADR-0038](../decisions/0038-object-collection-query.md) |
| `object-binding` | A coupled object-binding mode (`auto-create` / `strict`) is in effect and reported in discovery; deploying a verb relates to the existence of its object, and `DELETE /v1/<obj>` cascades to bound verbs. | provisional | draft §Object Binding; [ADR-0030](../decisions/0030-object-binding-modes.md) |
| `binary-values` | A non-JSON `PUT /v1/<obj>` stores the body as a content-addressed blob and a `GET` serves the bytes with the stored content type and an entity tag. | provisional | [ADR-0053](../decisions/0053-data-plane-enablers-query-negotiation-binary.md) |
| `active-properties` | Accessor verbs mediate data access: the reserved `:get`/`:update`/`:create`/`:delete` names dispatch on the object's own path. | provisional | draft §Active Properties; [ADR-0012](../decisions/0012-active-properties-accessor-verbs.md), [ADR-0031](../decisions/0031-object-policy-inheritance-accessors.md) |
| `set-list-accessors` | The accessor set additionally includes `:set` (partial/property write) and `:list` (collection enumeration). | provisional | draft §Active Properties; [ADR-0037](../decisions/0037-set-list-accessors.md) |
| `bare-path-accessor-dispatch` | A bare object-path request dispatches to the matching accessor verb rather than to the raw data plane. | provisional | draft §Active Properties; [ADR-0031](../decisions/0031-object-policy-inheritance-accessors.md) |
| `conditional-requests` | Entity tags and conditional requests (`If-Match`/`If-None-Match`) are honored on the data plane. | provisional | draft §Consistency |
| `atomic-conditional` | A data-plane conditional write is evaluated **inside** the object's write lock, so the check and the write are one compare-and-swap: at most one of two racing conditional writers succeeds. Strictly stronger than the `conditional` consistency level's best-effort precondition. | provisional | draft §Consistency; [ADR-0061](../decisions/0061-atomic-conditional-writes-and-cas.md) |
| `async-operations` | Long-running invocations may return an operation resource the client polls (`/operations/{id}`). | provisional | draft §Asynchronous Operations |
| `operations-listing` | The owner-scoped listing `GET /operations` exists beside the per-operation item route. | provisional | [ADR-0049](../decisions/0049-operations-listing.md) |
| `query-input` | A function accepts its input as a query-string parameter (`?input=`) in addition to the request body forms. | provisional | draft §Verb invocation; [ADR-0021](../decisions/0021-query-string-function-input.md) |
| `lifecycle-hooks` | The data-plane CRUD subset of lifecycle hooks fires: a committed `PUT`/`DELETE` invokes the object's reserved `onCreate`/`onChange`/`onDelete` verb under registrant authority, best-effort. | provisional | draft §Events; [ADR-0035](../decisions/0035-lifecycle-hooks-on-crud.md), [ADR-0039](../decisions/0039-lifecycle-hooks-and-events.md) |
| `event-subscriptions` | Events exist end to end: a verb may publish through the gated `event` capability and a client may tail a topic over Server-Sent Events. | provisional | draft §Publishing events, §Delivering events to clients; [ADR-0039](../decisions/0039-lifecycle-hooks-and-events.md) |
| `verb-subscriptions` | A subscription binding a topic to a target verb is a registered resource (`/v1/subscriptions`), fired under registrant authority. Distinct from the SSE-facing `event-subscriptions`. | provisional | draft §Events; [ADR-0045](../decisions/0045-schedules-and-subscriptions.md) |
| `schedules` | A schedule binding a time or recurrence to a target verb is a registered resource (`/v1/schedules`), fired under registrant authority. | provisional | draft §Events; [ADR-0045](../decisions/0045-schedules-and-subscriptions.md) |
| `targeted-invalidation` | Both halves of targeted live-view invalidation: the `Restact-Read-Set`(`-Coarse`) response headers on presentation-verb responses, and `?scope=subtree` SSE delivery with the auto-publish and payload-`object` requirements it makes normative. | provisional | draft §The read set of an invocation, §Delivering events to clients; [ADR-0083](../decisions/0083-targeted-live-view-invalidation.md) |
| `admin-reset` | The operator clean-reset endpoint `POST /admin/reset` is configured. | provisional | [ADR-0047](../decisions/0047-admin-clean-reset.md) |
| `admin-checkpoint` | Durable checkpoints are configured (`POST /admin/checkpoint` and/or the interval loop), and `@host/checkpoint` carries their lifecycle events. | provisional | draft §Publishing events (reserved host topics); [ADR-0048](../decisions/0048-durable-checkpoints-and-host-events.md) |
| `presentation-verbs` | The presentation-verb contract is endorsed: a `kind=function` verb declaring `produces: application/vnd.restact.ui+json` returns a declarative UI document drawn from the closed node catalog. | provisional | [`../presentation-verbs.md`](../presentation-verbs.md); [ADR-0056](../decisions/0056-presentation-verbs.md), [ADR-0057](../decisions/0057-presentation-verbs-normative.md) |
| `openapi-document` | `service.openapi` names an OpenAPI description of the server's live surface, carrying the companion `x-restact` extension members. | provisional | draft §Discovery; [ADR-0054](../decisions/0054-discovery-advertised-openapi.md) |
| `secrets-management` | A secrets mount is in service: object paths under the configured mount are natively mediated — a `value` member on a `PUT` is forwarded to an external backend and never persisted, stored, logged, or returned; `GET` serves metadata only, and the root listing omits unreadable references as always; the reserved members are refused outside the mediation on every tier (verb-tier writes naming `value` or `version`; non-value data-plane `PUT`s naming `version`) and non-JSON `PUT`s on mount paths are refused; mediated-path failures are `503`, never a value fallback. No path on the server returns a secret value. | provisional | draft §"Object data (the noun)", §Active Properties; [ADR-0087](../decisions/0087-secrets-backend-and-mediated-mount.md) |
| `verb-history` | Deployment history and metadata-only rollback exist on the verb-property plane. `GET /v1/{path}:verb/history` returns the registration's current hash triple (`sha256`/`source_sha256`/`source_media_type`), `owner`, `deployed_by`, first-deployed and code-deployed stamps, and a newest-first bounded ring of superseded versions — never blob bytes — gated on the registration's `write` policy (401/403 split). `POST /v1/{path}:verb/rollback` rebinds the registration's code to a ring entry named by an expected-echo of its full hash triple (a stale echo refuses, 409-class); a wasm verb rebinds the prior blob, a source-language verb re-runs source-deploy against the CURRENT runner for its media type; the rollback is `write`-gated under the ADR-0060 D1+D2 rules and never changes owner or policy. Absent stamps and empty history on records predating the feature are served honestly absent, never fabricated. | provisional | draft §Verb properties; [ADR-0089](../decisions/0089-verb-deployment-history.md) |
| `path-scoped-tokens` | A principal may mint a strictly-attenuated sub-credential of itself. `POST /v1/tokens/sub` (authenticated only; anonymous refused 401) takes `{prefix, ttl_seconds?}` and returns `{token, expires_at, prefix, read_only: true}`: a short-TTL bearer (default 300 s, ceiling 900 s — host constants; over-ceiling requests are clamped, never refused) carrying `aud: "restact-subtoken"`, confined to the single object-path prefix named at mint, **read-only in v1**. The mint refuses (`403`) any `prefix` the calling principal cannot itself read — scope ⊆ minter is enforced at mint against live policy, never trusted from the request — and is per-principal rate-limited (`429` on exhaustion). Presented as a bearer, a sub-token authorizes exactly: in-scope reads under the minting principal's own read authority, and nothing else — out-of-scope reads, every write/delete/manage/deploy, and minting a further sub-token are refused (`403`) structurally, independent of the underlying `$policy`; expiry refuses like any expired bearer. The sub-token read path is reachable from an opaque-origin browsing context (`Origin: null`) without credential reflection — the narrow CORS allowance of ADR-0092 D6. | provisional | [ADR-0092](../decisions/0092-path-scoped-sub-tokens.md) |

## Reserved

Names held by a specification but **not in service on the reference host**. They remain registered so
they are never reused for a different meaning.

| Token | Disposition | Status | Reference |
|---|---|---|---|
| `events` | The original umbrella token for the whole eventing section, superseded before it shipped by the two granular tokens `event-subscriptions` and `lifecycle-hooks`. Retained in the schema enum; never advertised. | reserved | [ADR-0039](../decisions/0039-lifecycle-hooks-and-events.md) |
| `property-defaults` | The bare declared-`default` fallback, folded into the `property-inheritance` superset when ADR-0040 was superseded by ADR-0031. A server implementing only the narrower behavior would advertise this; the reference host implements the superset and advertises `property-inheritance` instead. | reserved | [ADR-0040](../decisions/0040-property-value-inheritance.md) |
| `collections` | Reserved for the collection conventions (listing, pagination, filtering, field masks) as an independently-advertised feature; the reference host advertises the narrower `object-listing` / `object-query` pair instead. | reserved | draft §Collections |
| `jsonapi` | Reserved for the OPTIONAL JSON:API representation (`application/vnd.api+json`); not offered by the reference host. | reserved | draft §Optional JSON:API representation |

## Notes

- **Absence is meaningful.** A client that cannot find a token MUST take the unadvertised path, not
  probe for the behavior: a feature detected by trial is a feature that will be assumed on the next
  server that answers the probe by accident.
- **A token advertises a contract, not an implementation.** A server MAY advertise a token while
  omitting the header, field, or response it would produce in cases where it knows its answer would
  be incomplete, wherever the feature's own text says so (see draft §The read set of an invocation);
  what it MUST NOT do is emit a value that is wrong.
- Tokens whose behavior is a *capability method* are listed here and in
  [`capability-interfaces.md`](capability-interfaces.md) from opposite directions: this registry
  names what discovery advertises, that one names what a component imports.
