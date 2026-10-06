# REST/ACT — Conceptual Model

This document is the canonical, implementation-facing description of the REST/ACT protocol's
ideas. The normative wire format lives in the Internet-Draft (`spec/draft-*.md`); this file
explains *why* the protocol is shaped the way it is. Decisions marked **[ADR-NNNN]** have a
record in [`spec/decisions/`](decisions/).

> **Design north star.** A *small normative grammar* + *layered conventions*. The core protocol
> is tiny and stable; everything rich (a world API, an authorization vocabulary, extra languages,
> cloud executors) is a layered convention an implementation MAY adopt. A boring business API
> uses a thin slice; a LambdaMOO/Second-Life-grade user-built world uses the whole thing — and
> they are the *same protocol*. Designing for the grand case is what makes the simple cases fall
> out for free.

---

## 1. The core idea: objects, with data and verbs

REST models a system as **resources** (nouns) manipulated through a uniform interface. REST/ACT
treats each resource as an **object** that has both **data** (its representation) and **verbs**
(units of functionality that run on the server), and lets clients upload and invoke those verbs
over ordinary HTTP. A verb is to a noun what a method is to an object.

This is deliberately the LambdaMOO object model expressed in REST terms **[ADR-0005]**:

| LambdaMOO | REST/ACT |
|---|---|
| object | a resource at a path — `/animals/dogs/fido` |
| properties (data) | the resource's representation (`GET /animals/dogs/fido`) |
| verbs (code) | verbs addressed off the object — `/animals/dogs/fido:noise` |
| parent / inheritance | the path hierarchy: `fido`'s parents are `dogs`, `animals`, `/` |
| `obj:verb` call searching up the parent chain | invocation resolves up the path |
| owner + r/w/x flags | owner + an authorization policy per object/verb |

REST/ACT operates at **Richardson Maturity Level 2** and *extends* the uniform interface with
action and inheritance semantics — an intentional, principled departure from "pure" REST,
modeled on OData Actions/Functions and Google AIP-136.

## 2. Everything is an object — including verbs

The system has one organizing structure — a tree of objects — addressed by path:

- An **object** (`/animals/dogs/fido`) has **data** (its representation) and **verbs**.
- The **path hierarchy is the inheritance chain.** `fido` inherits verbs (and, by convention,
  properties) from `dogs`, then `animals`, then the root.
- **A verb is itself an object** with its own properties. `/fido:noise` is the verb; its
  properties live at `/fido:noise/<property>`. This is the same relationship data has to a
  noun, applied to verbs **[ADR-0006]**.
- **An object's data and its verbs are independent planes by default**, so a verb can exist
  without stored data (FaaS-style). A server MAY instead *couple* them — making the object the
  entity that owns its verbs, so defining a verb on a missing object creates it (or is refused)
  and deleting the object removes its verbs. This is the server's **object-binding** mode
  (`implicit`/`auto-create`/`strict`), advertised in discovery **[ADR-0030]**.

So there are exactly three addressing forms, and the grammar the spec defines normatively is
tiny:

```
/obj                  the object's data (the noun)
/obj:verb             the verb (bare form = invoke)
/obj:verb/<property>  a property of the verb
```

## 3. Verb taxonomy (from OData)

| | Pure (no side effects) | Side-effecting |
|---|---|---|
| **Name** | **Function** | **Action** |
| **Invoked with** | `GET /obj:verb` (safe, cacheable) | `POST /obj:verb` |
| **Composable / chainable** | freely | only when explicitly declared + authorized |

- **Bound** verbs attach to an object/collection: `POST /docs/123:summarize`.
- **Unbound** verbs are service-level: `POST /:bulkImport`.

## 4. Addressing **[ADR-0001, ADR-0006]**

### Object data (the noun)
```
GET|PUT|POST|PATCH|DELETE /animals/dogs/fido     → CRUD the object's data
```

### Invocation (the bare verb)
`:verb` keeps the AIP-136 colon convention; the HTTP method follows the taxonomy:
```
POST /animals/dogs/fido:noise     → run an action (side effects)
GET  /animals/dogs/fido:noise     → run a pure function (cacheable)
```
Invocation **resolves up the inheritance chain**: `:noise` on `fido` searches `fido`, then
`dogs`, then `animals`, then `/`, and runs the first match — **bound to `fido`** (`this` = fido).
When one level holds both a literal definition (`counters/2`) and a wildcard one (`counters/{id}`),
the **most specific** wins (literal beats `{id}`), independent of deploy order — ADR-0029.

### Verb properties (the program itself, and more)
A verb is an object, so its facets are addressed as properties and operated on with ordinary
HTTP methods:
```
GET    /animals/dogs/fido:noise/code     → read the code (Accept negotiates representation)
PUT    /animals/dogs/fido:noise/code     → upload/replace the code (Content-Type = language)
DELETE /animals/dogs/fido:noise/code     → remove it
GET|PUT /animals/dogs/fido:noise/policy  → the authorization policy
GET    /animals/dogs/fido:noise/meta     → owner, limits, signature, declared caps + call-graph
```

**`code` / `policy` / `meta` are RECOMMENDED conventional property names, not requirements.** An
implementation MAY expose none, some, all, or additional verb properties, and MAY restrict the
methods per property (e.g. accept `PUT …/code` but never serve `GET …/code`). Reserved
well-known names are registered (a *Specification Required* registry); user-defined verb
properties are allowed but MUST NOT shadow reserved names. Clients learn what a host supports
via `OPTIONS /obj:verb` (and `OPTIONS /obj:verb/<prop>`) and the discovery manifest — they never
guess. Each property is governed by the verb's policy (`read-code`, `write-code`, … actions).

Writing follows the prototype/inheritance model: `PUT /fido:noise/code` defines `noise` *on
fido* (an override); `GET /fido:noise/code` returns the *effective* code (resolving up) with a
header naming where it is defined.

### The grammar is recursive
`:verb` and `/<property>` **compose** with no new syntax — a verb is an object, its properties
are objects, and so on. One parse rule (`segment = name? (":" verb)?`, applied left-to-right)
generates the whole space:

```
/fido:bark/code:compile     invoke `compile` on bark's code
/fido:bark/code:validate    validate the code before activating it
/fido:bark/policy:build     author the policy via a `build` verb
/fido:bark/meta:seal        mark the verb final / non-overridable
```

These deeper forms are **optional conventions** a host MAY support and advertise; the core only
defines the recursive grammar. Simple cases never go past `/obj:verb`.

### Relationship to Google AIP-136
The `:verb` convention is adopted **verbatim from Google AIP-136** (custom methods): the colon,
camelCase verb names, the ban on standard-CRUD verb names and prepositions, and GET-for-pure /
POST-for-side-effecting. REST/ACT **extends** it: AIP-136 only ever places a colon-verb at the
*end* of a path and is silent on what follows, whereas REST/ACT treats the verb as a traversable
object. This is a non-conflicting superset — **any AIP-136-compliant endpoint is already a valid
REST/ACT endpoint.** See §13.

## 5. Cross-cutting protocol semantics

- **Errors:** RFC 9457 *Problem Details* (`application/problem+json`) with `restact_code` /
  `restact_verb` extension members.
- **Idempotency:** the `Idempotency-Key` header for retry-safe `POST` actions.
- **Async:** long-running invocations return `202 Accepted` + `Location: /operations/{id}`;
  clients poll; `DELETE` cancels.
- **Discovery:** `OPTIONS` for per-resource capabilities (methods, verb properties, accepted
  source languages), plus a `/.well-known/restact` manifest of verbs, kinds, limits, declared
  capabilities, and the declared call graph.
- **Status codes:** reuse standard HTTP — `200/202` success · `400` bad input · `401/403`
  authn/authz · `429` quota / rate / budget · `404` no such verb/property · `408` timeout ·
  `409` idempotency conflict · `412` precondition (etag) failed · `413` oversized module/input ·
  `415` unsupported source language · `508` composition cycle / depth.

## 6. Execution & capability model **[ADR-0002]**

Every verb executes as a **WASI 0.2 Component Model** component (`wasm32-wasip2`). Its **WIT
world** declares exactly which host interfaces it imports — *deny-by-default, no ambient
authority*. Capabilities are **layered interfaces** an implementation grants per policy
**[ADR-0009]**:

- **minimal** — `log` only (most business verbs).
- **caller identity** — a read-only view of the runs-as-caller principal (`subject`,
  `is-anonymous`, `roles`, `scopes`, `claim`), **specified and implemented** as the `identity`
  interface **[ADR-0027]**. *Ambient* like `log`, not gated: it grants no authority the verb does
  not already hold (it executes *as* this caller) and cannot leave the egress-free sandbox, so it is
  linked with no grant or attenuation. Lets a verb audit, key per-user data, or personalize.
- **world** — the object-graph API for environment-grade use: read/write `this`'s data, read up
  the parent chain, list children, and `invoke` sibling/child/parent verbs. The first slice of this
  tier is **specified and implemented** as the gated `object` interface **[ADR-0023]** — a verb
  reads (`get`) and writes (`set`) the bound object's declared data properties, and reads another
  object's by path (`get-at`, up the parent chain or any ACL-permitted path), ACL- and scope-aware
  (`instance`/`shared`, `final`; ADR-0020), evaluated against the runs-as-caller principal. It also
  **writes** another object by path (`set-at`, gated as the caller — the cross-object write-policy
  intersection) and **introspects** an object's shape (`shape`/`shape-at`: readable properties +
  readable children + invokable verbs) **[ADR-0033]**. Binary (non-UTF-8) values are the next
  increment. `invoke` is the separate `compose` interface (§8).
- **domain-specific** — additional host interfaces (key-value, allow-listed egress, …).

This is what makes a verb more than a pure input→output function: a verb **acts on server-side
data** — its own object, and (as the tier grows) its ancestors and other ACL-permitted paths —
which is the foundation for environment-grade, LambdaMOO-style worlds. Data access is *gated* and
*attenuated* exactly like composition: only a verb whose WIT world imports `object` can reach it,
and never beyond what the caller and the property's ACL allow.

A verb that doesn't import an interface provably cannot reach it. Reference runtime: **Wasmtime**
(Cranelift). Resource control: **epoch interruption** (wall-clock) + optional **fuel**
(deterministic CPU) + **`ResourceLimiter`** (memory); AOT-compile at upload, content-addressed,
reused per invocation. See [`spike-findings.md`](spike-findings.md) for verified behavior and
recommended default limits.

### Consistency **[ADR-0013]**
REST/ACT does **not** mandate one consistency model — it must span stateless FaaS (eventually-
consistent external storage) to a monolithic transactional store. A server **advertises** its
**consistency level** (and MUST NOT over-claim), from a defined vocabulary: **eventual** →
**conditional** (single-resource immediate + `ETag`/`If-Match`) → **atomic-invocation** (a verb's
mutations are all-or-nothing) → **transactional** (a same-server composition tree is one
serializable transaction, mirroring the shared budget; conflict → `409`). A verb MAY declare a
minimum level it needs. These are *observable guarantees only* — storage, durability, and
replication are implementation-defined. Verbs are **stateless** (all persistence is object data);
cross-server calls are independent; cross-object references are links with application-defined
integrity (not core).

### Events, triggers, and scheduling **[ADR-0014]** (optional)
Beyond client-initiated calls, a host MAY invoke verbs **server-initiated** — in response to events
or schedules. An event is a named payload on a *topic* (an object path); *publishing* is the only
new primitive (a host capability), and everything that *handles* an event is an ordinary verb.
Three handlers, all reusing existing constructs: **lifecycle hooks** = reserved `on…` verbs invoked
on the affected object and resolved up the inheritance chain (exactly like accessor verbs);
**subscriptions** and **schedules** = ordinary registered resources binding a topic/time to a target
verb. A server-initiated invocation runs with the **attenuated authority of the principal who
registered** it (cost charged to them), each firing a distinct atomic invocation under the usual
limits and composition rules. Client push is a transport concern (SHOULD: Server-Sent Events on the
topic path). This makes "your code runs when others interact with you," NPC heartbeats, lifecycle
triggers, and webhooks expressible with no new core machinery.

The **lifecycle-hook CRUD subset is implemented [ADR-0035], [ADR-0039]** (feature `lifecycle-hooks`):
a data-plane `PUT` fires the bound object's `onCreate` (new) / `onChange` (existing) verb and a
`DELETE` fires `onDelete`, after the mutation commits. These hooks are reserved **actions** and run
under **registrant authority [ADR-0039]** — as the principal who deployed the hook (its owner), billed
to the owner's tenant, with the owner's identity and `object` capabilities, *not* the writer's. That
is what makes "your code runs when I touch your object" safe: the triggering visitor's authority never
leaks into the hook, so a hook can never read the writer's data/claims and exfiltrate them (the
confined-deputy/owner-acts-as-owner rule, §8). They fire **best-effort** — a hook error never rolls
back the mutation — through the ordinary invocation path (limits / the owner's quota / `execute`-policy
enforced), and a hook→write→hook chain is bounded by a hook-depth cap. The rest of eventing (the
`publish` capability, subscriptions, schedules, SSE) ships behind separate event tokens [ADR-0039].
A verb subscription is **read-gated** exactly as an SSE stream is **[ADR-0110]**: the registrant must
be able to read the topic both when it registers and at every delivery, so revoking a read stops the
deliveries, and a refused delivery is skipped and logged, never retried.

## 7. Authorization & identity **[ADR-0007, ADR-0008]**

**Authentication** uses standard OAuth 2.0 / OIDC bearer tokens (RFC 6749/6750) carrying a
principal and (optionally) scopes/claims.

**Authorization** is a single canonical **policy model**, expressive enough for any case, that
binds directly to the JWT:

```yaml
# canonical: an ordered rule list
policy:
  - { effect: allow, subjects: [owner],                      actions: [read, write, execute, manage] }
  - { effect: allow, subjects: [public],                     actions: [read, execute] }
  - { effect: allow, subjects: ["scope:act.write"],          actions: [write] }
  - { effect: allow, subjects: ["claim:org=acme", "role:editor"], actions: [write] }
  - { effect: deny,  subjects: ["sub:mallory"],              actions: [execute] }
```
Subject matchers: `owner`, `public`, `sub:<id>`, `role:<r>`, `group:<g>`, `scope:<oauth-scope>`,
`claim:<k>=<v>`. Actions map from operations: `read`(-data/-code), `write`, `execute`, `manage`.

A compact **MOO-style profile** is a *bidirectional projection* of the canonical model:
```yaml
owner: alice
read: public
execute: public
write: owner          # expands to canonical rules with a defined, exact mapping
```
- *simple → canonical*: always (pure expansion). A host MAY accept the profile on the wire and
  store canonical.
- *canonical → simple*: offered only when the policy matches the recognized simple shape;
  otherwise the host shows "advanced policy."

So the spec is full-ACL underneath, but a host that wants LambdaMOO simplicity can present (and
even restrict itself to) the simple knobs and translate. The v1 reference implementation MAY
support only the simple subset; the spec still defines the full model.

**Execution identity: runs-as-caller (v1).** A verb runs with the **caller's principal**. The
invariant:

> A verb's effective authority = **caller's permissions ∩ the verb's declared capabilities ∩ the
> target's policy.** A verb can never do anything the caller couldn't do directly, nor anything
> it didn't declare.

Cost is charged to the caller. `runs-as-owner` (set-uid, LambdaMOO-style) is **deferred** — it
is the confused-deputy footgun and will be a future, explicitly-gated feature.

**The social-media case** ("your code runs when others interact with you") is a server-initiated
**trigger** (see Events, §6): the profile owner *registered* the verb, so it runs with the
**owner's attenuated authority** (never the visitor's), is charged to the owner, and observes only
what the policy exposes about the visitor through the event payload. The visitor is protected
precisely because the code runs as the *owner* and therefore cannot act as the visitor; capability
attenuation and the owner's quota bound it further. (Client-initiated calls remain runs-as-caller;
server-initiated triggers run as their registrant — there is no third, undefined "interaction
principal.")

## 8. Composition — one verb calling another **[ADR (composition, see concepts §8 in plan)]**

A verb may call another via the `world` interface's `invoke` (by path, resolving up the tree).
Host-mediated, deny-by-default:

1. **Declared call graph** — a verb declares every verb it may call; undeclared edges are refused
   before execution; the graph is statically auditable.
2. **Authority attenuates, never escalates** — the callee runs with a subset of the caller's
   authority (consistent with runs-as-caller).
3. **One shared budget for the whole call tree** — sub-invocations debit a single pool (the
   primary denial-of-wallet defense for chains).
4. **Limits** — max depth, max fan-out, host-side cycle detection.
5. **Side-effect rule (OData)** — functions chain freely; actions chain only when declared.
6. **Cross-server composition = REST/ACT calling REST/ACT over HTTP** (the protocol is recursive)
   — the "verb calls a verb on a remote MCP service" / federation case.

### Active properties (accessor verbs) **[ADR-0012, ADR-0031]**
Resource *data* MAY also be backed by code — computed/virtual properties, read-time redaction,
write-time validation/triggers — without any new mechanism. The standard data-method names
(`get`/`list`/`create`/`update`/`set`/`delete`, which AIP-136 already bars as custom-verb names)
are reserved as **representation accessors**: a `get` accessor produces an object's representation
and MAY *compose* its children's accessors (`/pet/dog:get` → `/pet/dog/tail:get` → …), inheriting
all of composition's safety (shared budget, cycle detection, attenuation). Getters are functions
(pure → cacheable); setters are actions; accessors resolve up the inheritance chain (so a base type
can define defaults a subtype overrides, including a "super" call). This is GraphQL-resolver-like
but REST-native and recursive. It is **entirely optional and pay-for-what-you-use**: plain data
stays plain. **Now implemented [ADR-0031], [ADR-0037]:** a bare `GET`/`PUT`/`PATCH`/`POST`/`DELETE /obj`
dispatches to a defined accessor when one resolves (else serves stored data), trying candidates in
preference order — `GET`→`:get` then `:list` (collection enumeration), `PUT`→`:update`, `PATCH`→`:set`
(partial/property write) then `:update`, `POST`→`:create`, `DELETE`→`:delete`; the reference host has
this **on by default** (server-selected, `RESTACT_ACCESSOR_DISPATCH` is the kill-switch, advertised as
`accessorDispatch` + `set-list-accessors`). Because dispatch goes through the ordinary
invoke path, the accessor's own `execute` policy *is* the object-level authorization for that
operation — layered above the baseline object policy (`$policy`, §7/§13) that applies when no accessor
is defined. "Wrapping vs. virtual" and computed-`ETag` are decided by the accessor's granted
capabilities, not by new core rules.

## 9. Language-agnostic verbs **[ADR-0010]**

WASM is the execution substrate, but authors aren't limited to it. The upload **`Content-Type`
declares the source language**; the host decides how to store and run it — either by compiling the
source to a component at upload, or by storing the source and **interpreting** it through a
host-provided runtime that is itself a component:

- `application/wasm` → run directly.
- `text/javascript` → stored as source and **interpreted** at invoke time by an embedded QuickJS
  runner — one trusted `wasm32-wasip2` component the host ships, which `eval`s the uploaded
  `function invoke(input){…}` inside the same sandbox/limits as any verb and bridges the host
  capabilities (`log`, `compose`, `obj.get`/`set`/`getAt`) to JS globals. There is **no per-upload
  compilation** (so no compiler attack surface), and a JS verb has the same behaviors as a wasm verb
  **[ADR-0024]**.
- `text/x-python` → stored as source and **interpreted** at invoke time by an embedded monty
  runner — one trusted `wasm32-wasip2` component the host ships, which evaluates the uploaded
  `def invoke(input)` inside the same sandbox/limits as any verb and exposes the same host
  capabilities (`log`, `compose`, `obj.get`/`set`/`get_at`). There is likewise **no per-upload
  compilation**, and a Python verb has the same behaviors as a wasm verb **[ADR-0025]**.
- `text/x-rust`, `text/x-moocode`, … → compiled/transpiled to a component, *if* the host has a
  (sandboxed) toolchain — still aspirational; server-side Rust compilation is deferred.

The host stores the original source (and, for the compile path, the compiled WASM —
content-addressed); `GET …:verb/code` honors `Accept` to return the source. The executable is always
a component, so it passes the import allow-list + limits regardless of source language. Discovery
advertises which source languages a host accepts via a `source-languages` feature and an
`acceptedSourceLanguages` list (`415` otherwise). This is what makes JavaScript upload — and an
eventual **LambdaMOO-core transpiler** — possible without touching the core protocol.

## 10. Executor abstraction & cloud portability

The host does not hard-wire in-process Wasmtime. An **`Executor`** seam lets the *same* component
run in-process or be delegated to a cloud sandbox (Cloudflare Workers for Platforms, AWS Lambda
tenant-isolation, GCP Cloud Run, Azure Hyperlight-Wasm). The spec stays executor-agnostic: a
verb's declared limits are normative regardless of backend, mapped onto each backend's knobs at
deploy time. Pure functions (`GET`) are cacheable/edge-deployable. **Write a verb once; run it on
any compliant REST/ACT server, on any cloud.**

## 11. The layered spec (how it stays simple)

| Layer | Normative strength | Examples |
|---|---|---|
| **Core grammar** | MUST | `/obj`, `/obj:verb`, `/obj:verb/<prop>`; invocation + inheritance resolution; runs-as-caller; capability deny-by-default; limits exist; Problem Details errors |
| **Conventions** | SHOULD / registry | well-known verb properties (`code`/`policy`/`meta`); the MOO permission profile; the verb taxonomy |
| **Capability interfaces** | MAY (layered WIT) | `log` → `world` (object graph) → domain-specific |
| **Auth profile** | MAY / SHOULD | canonical policy + OAuth/OIDC binding; runs-as-owner (future) |
| **Languages & executors** | MAY | JS/other source via MIME; cloud executor backends |

**Conformance [ADR-0015]:** this is made concrete by a small mandatory core (addressing +
invocation + capability-confinement + limits + runs-as-caller + Problem Details + a discovery
document) plus **optional features a server advertises** — the data plane, code upload, composition,
accessors, events/triggers/scheduling, async operations, conditional requests + consistency level,
collection conventions, and the JSON:API representation are all optional and independently
advertised. A client never assumes an unadvertised feature; a verb MAY declare what it requires
(features + minimum consistency level) and a server refuses verbs it cannot satisfy (`501`). This is
what lets one implementation be a thin stateless FaaS gateway and another a full transactional
real-time world server — both conformant, running the same verbs where requirements match.

## 12. Sequencing **[ADR-0004]**

Spike → spec → implementation. The Phase 1 spike is complete (see `spike-findings.md`); the
Internet-Draft (Phase 2) is written against it.

## 13. Alignment with Google AIP & JSON:API **[ADR-0011]**

REST/ACT is positioned as a **compatible extension of the Google API Design Guide (AIP)** — it
inherits a large, battle-tested body of convention rather than reinventing it.

**Inherited from AIP (the object-data plane):**
- Resource naming + collection/resource alternation (AIP-122); standard methods Get/List/Create/
  Update/Delete → HTTP GET/POST/PATCH/DELETE (AIP-131–135).
- Custom-method colon syntax + verb naming + GET/POST rules (AIP-136) — see §4.
- **Partial update/read** via field masks: `update_mask` on PATCH (`*` = full replace), `read_mask`
  on GET (AIP-161).
- **Pagination**: `page_size` / `page_token` / `next_page_token` (AIP-158).
- **Filtering / ordering**: `filter` (AIP-160 grammar) and `order_by` (AIP-132).
- **Operations**: the async `202 → /operations/{id}` resource carries AIP-151 fields (`done`,
  `result`, `error`, `metadata`).

**Adapted to be HTTP-native** (AIP puts these in the body because gRPC lacks headers; REST/ACT
uses real HTTP):
- **Concurrency**: `ETag` + `If-Match` / `If-None-Match` (RFC 7232), `412` on mismatch — not an
  in-body etag field.
- **HATEOAS**: `Link` headers (RFC 8288) and/or a `$links` object; full relationships in the
  optional JSON:API representation.

**Errors**: RFC 9457 Problem Details remains the format; for multi-field validation we add an
`errors` array extension whose entries carry JSON:API-style `source.pointer` / `source.parameter`.
AIP-193's gRPC `Status` is *not* adopted (a `restact_grpc_code` extension documents the mapping).

**Representations**: native = plain JSON keyed by the path (identity is the URL). **JSON:API**
(`application/vnd.api+json`) is an *optional, content-negotiated* representation for clients
wanting `relationships` + `included` HATEOAS. HAL is not adopted. When serving JSON:API, avoid
its `:`-prefixed extension-member mechanism — `:` is REST/ACT's verb separator.

**Object-level policy + inheritance [ADR-0031].** An object carries a baseline authorization policy
`$policy` (`{read, write, delete}`, canonical matchers) layered under any accessor verb's `execute`
policy — gating CRUD at the object level (`read` denials read as not-found; default = public-read,
owner-write/delete, first-writer-owns). Declared data properties may opt into **value inheritance**
(`inherit`): a concrete object that lacks a value falls back to the nearest ancestor's value, then the
declared `default` — applied identically via REST or via a verb's `object` capability, gated by the
property's read ACL. Both default to today's behavior, so plain REST is unaffected. `$policy` is never
part of the representation; a manager reads it back through a metadata channel —
`GET /v1/<obj>?meta=policy` (feature `object-policy-read`) returns the effective `{owner, read, write,
delete}`, gated on the same `write` authority that sets it. This is *like* the verb `:policy`/`:meta`
side channels in keeping object metadata off the representation, but — **unlike** them — it is
**manage(write)-gated and answers a denial with not-found (404), not 403**: object existence is not
otherwise discoverable, so a 403 would be an existence oracle (whereas a verb's existence is already
public via discovery). Denied and absent are therefore indistinguishable.

**Prefix-inherited object policy [ADR-0062].** A server MAY additionally let a `$policy` marked
`inherit: true` act as a **governing anchor** for the objects beneath its path (feature
`object-policy-inheritance`, off by default): a descendant that lacks its own `$policy` inherits the
nearest marked ancestor's whole policy, with `owner` resolving against the *anchor's* owner (so a
workspace owner keeps authority over editor-created descendants — governance is absolute, and revoke
means revoke). A first write under a governed tree is admission-gated by the anchor's `write` policy
before first-writer-owns, and rewriting a governed descendant's own `$policy` requires the anchor's
owner (a manage act). When enabled, `?meta=policy` gains a `source` field (`"self"`/`"default"`/the
anchor path). Disabled, governance stays strictly per-object and behavior/discovery are unchanged.

**Reserved/system fields** in the native representation are prefixed **`$`** (`$name`, `$uid`,
`$create_time`, `$update_time`, `$links`, `$verbs`, `$owner`, `$policy`), clearly distinct from user
data. `$` is
chosen over a leading `_` because JSON:API forbids leading underscore (so `$` preserves JSON:API
compatibility; HAL's `_links` is the outlier). **User data MUST NOT use `$`-prefixed keys.**

Net effect: this closes REST/ACT's prior gaps — optimistic concurrency, pagination, partial
responses, and HATEOAS links — all in scope for the Phase 2 Internet-Draft.
