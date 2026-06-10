# REST/ACT — Quality & Consistency Review

**Date:** 2026-06-09
**Branch reviewed:** `moo-demo` (HEAD `e203dcb`)
**Scope:** host implementation (`host/src/`), the normative spec
(`spec/draft-byrd-restact-protocol-00.md`), the conceptual model (`spec/concepts.md`),
the ADRs (`spec/decisions/0001–0041`), the OpenAPI extension, the conformance suite,
the test scripts, the Rust SDK, the examples, and the docs.

## How this review was done

Six parallel reviews were run over the corpus — (1) spec↔code consistency, (2) HTTP/control-plane
correctness, (3) execution-engine + store + WIT correctness, (4) a security audit against the
project's stated threat model (*untrusted, possibly malicious uploads from day one*), (5) the spec
as a standalone protocol document, and (6) tests/scripts/SDK/docs drift. Every finding below was
required to cite `file:line`. The four Critical findings and several Major ones were then
**re-verified by hand** against the current source; those are marked **[verified]**.

## Branch context (read first)

This is the `moo-demo` branch. It carries ADR-0039-era work — the **event bus / SSE surface** and
**lifecycle hooks that run under registrant (verb-owner) authority** — that the normative draft,
`spec/concepts.md`, and `CLAUDE.md` do **not** describe (they still document the older
*run-as-caller, data-plane-only* hook model and reserve eventing "for a future profile"). A large
share of the divergences below stem from that: the implementation moved ahead of the spec and the
ADR trail was not reconciled. Where a finding is moo-demo-specific it is noted.

The default deployment is **open** (anonymous-only, no auth, in-memory store). Many of the security
findings are about what happens once `RESTACT_JWT_SECRET`/OIDC is enabled but the object-data access
controls (`$policy`, per-property ACLs) are relied upon — i.e. exactly the multi-tenant posture the
project is aiming for.

---

## Severity summary

| Severity | Count | Theme |
|---|---|---|
| **Critical** | 4 | Object-capability access-control bypass; GET-function purity unenforced; composition budget overspend |
| **Major** | 18 | Uploader-set limits uncapped; lifecycle-hook authority contradiction; anonymous-identity sharing; spec lagging the implementation; conformance gaps |
| **Moderate** | ~30 | Auth fall-open edges, concurrency races, DoS hardening gaps, spec underspecification, doc drift |
| **Minor** | ~25 | Header hygiene, editorial/cross-ref drift, missing tests, polish |

---

# CRITICAL

### C1 — The `object` capability does not enforce the object-level `$policy` or registry-wide per-property ACLs that the data plane enforces *(cross-tenant read & write)* **[verified]**

**Where:** `host/src/wasm_exec.rs:546-595` (`HostState::get`/`set`/`get_at`), `host/src/wasm_exec/props.rs:44-110`
(`prop_read`/`prop_write_check`), `host/src/wasm_exec/data.rs:514-549` (`object_get_at`) — contrast
`host/src/wasm_exec/data.rs:253` and `:417` where the data plane *does* enforce it.

The data plane (`read_object`, `write_object_props`) gates every access on the whole-object baseline
policy: `object_policy_from_attrs(&attrs).allows_read/_write(principal, owner)` (data.rs:253, 417),
and resolves each property's ACL **registry-wide** via `registry.resolve_property` so that a key
declared by *another* verb on the object is honored. The `object` capability does neither
consistently:

- **Bound `get`/`set`** call `prop_read`/`prop_write_check` with `d.props` = **only the invoking
  verb's own `dv.data_properties`** (built at `wasm_exec.rs:907-911`) and `d.owner` = **the verb's
  own owner** (`dv.policy.owner`, `wasm_exec.rs:909`). For any property the *invoking* verb did not
  declare, `prop_read` returns `instance.get(name)` raw (props.rs:64) and `prop_write_check` returns
  `Ok(false)` → write allowed (props.rs:107) — **no `$policy` check and no other-verb ACL check.**
- **`get_at`** (`object_get_at`) resolves the property registry-wide and checks the per-property ACL,
  but **never** applies `object_policy_from_attrs` — so an object protected purely by
  `$policy.read:[owner]` (the documented ADR-0031 mechanism) is fully readable through `get_at`.

**Why it matters:** In the default `implicit` binding mode anyone may deploy a verb bound to *any*
object path (`object_binding_gate` returns `Proceed`), and the `object` capability is granted to every
uploaded verb by default (`grant_data = p.object != Some("deny")`, and the shared JS/Python runner
imports it). So an uploader can:
- read another tenant's `$policy`-protected object data via `get_at("victim/obj","secret")` from a
  verb bound to the *attacker's own* object, and
- read **and write** undeclared/default-ACL properties of a victim object by binding a verb to it —
  bypassing both `$policy.write` and any per-property write ACL declared by the victim's own verbs.

This defeats the advertised `object-policy` access control and contradicts `wit/object.wit`'s stated
invariant that "a verb can never read or write what the caller could not." It is the single most
serious gap: the capability is *supposed* to be exactly equivalent to a data-plane operation by the
caller, and it is not.

**Fix:** Route all `object`-capability reads/writes through the same logic as
`read_object`/`write_object_props`: apply `object_policy_from_attrs(...).allows_read/_write` in the
bound `get`/`set` snapshot path, in `object_get_at`, and in the buffered undeclared-write path; resolve
property declarations registry-wide (not from the single invoking verb's `d.props`); use the object's
`$owner` for the `owner` matcher, not the verb's owner.

---

### C2 — GET functions can mutate observable state; the two "function purity" MUSTs are unenforced **[verified]**

**Where:** `host/src/wasm_exec.rs:556-636` (`object::set`/`set_at`/`event::publish` check only
`effective.data`/`effective.event`, never the verb kind), `:500-540` (`compose::invoke` calls
`invoke_core` with no callee-kind constraint), `:1001`/`:1037` (kind is checked **only** at the HTTP
root). Spec: `spec/draft-byrd-restact-protocol-00.md:309` ("A server MUST NOT permit a `GET`
invocation to mutate observable state") and `:592-596` ("A function MUST NOT invoke an action").

The verb kind (function vs action) is enforced only at the top-level `invoke`/`invoke_metered`
wrappers (`if dv.kind != req`). Once inside, `object.set`/`set_at` and `event.publish` write durable
state with no kind check, and `compose::invoke` re-enters `invoke_core` directly — so a `kind=function`
verb can call an action and can write object state on a `GET`. Deploy-time validation
(`wasm_exec/deploy.rs:15-31`) constrains only reserved accessor/hook names; it never refuses the
`object`-write grant to a function.

**Why it matters:** "GET is safe and cacheable" is the protocol's headline claim, and it is unsound:
a function can mutate state on a request that RFC 9111 intermediaries will cache and replay, and an
accessor `:get` (a function) can have side effects. The spec also never says *how* the MUST is to be
met (deploy-time refusal? runtime trap? which `restact_code`?), so even implementations that try to
enforce it will diverge.

**Fix:** Thread the root invocation kind down the composition tree (refuse function→action edges in
`compose::invoke`), and deny `object.set`/`set-at`/`event.publish` (and the buffered persist) when the
root kind is `function` — or refuse the write-bearing grant to a function at deploy. Specify the
chosen mechanism and error code in the draft; add conformance checks for both MUSTs.

---

### C3 — Shared composition fuel budget is not reserved on entry: a call tree overspends it (~depth×) and under-counts the per-tenant quota **[verified]**

**Where:** `host/src/wasm_exec.rs:844-848` (read-only `pool.load`), `:953-955` (debit happens only
*after* the frame returns), `:1054-1059` (`run_tree` computes `consumed = budget.saturating_sub(pool.load())`).

`invoke_core` fuels each frame with `sub_fuel = remaining.min(dv.limits.fuel)` where
`remaining = pool.load(Acquire)`, and debits the pool **only after** the frame finishes. So while a
parent is suspended mid-execution at a `compose.invoke` call, its consumption has **not** been
debited yet — the child reads the same undiminished `remaining` and is fueled up to its own per-verb
limit again. Across a linear chain (MAX_DEPTH = 8, default per-verb fuel 200M) the tree can
collectively burn up to ~8 × the intended shared budget. Because `run_tree`'s final
`consumed = budget.saturating_sub(pool.load())` saturates at `budget`, the per-tenant quota is
debited at most one budget while the tree actually consumed several — and the process-isolation
worker reports the same saturated figure.

**Why it matters:** Directly violates ADR-0022's "single shared per-request compute budget" guarantee
(CPU amplification under composition) and under-counts the denial-of-wallet quota by the same factor —
a deployer can build a fully deny-by-default-passing call chain that burns far more CPU than the
budget/quota intends. The outer `RESTACT_REQUEST_TIMEOUT_MS` is the only remaining backstop, and it
is disableable and (per M-series findings) bypassable.

**Fix:** Atomically reserve a frame's `sub_fuel` from the pool (`fetch_sub`) *before* running it so
descendants/concurrent frames see the reduced remaining, then refund the unused remainder on return;
or fuel the whole tree from one shared store-level counter rather than per-store budgets.

---

### C4 — Lifecycle hooks run under registrant (verb-owner) authority while the spec, concepts doc, and CLAUDE.md all specify run-as-caller — an unreconciled, security-relevant contradiction **[verified]**

**Where:** `host/src/wasm_exec.rs:218-272` (`fire_hook`: "Runs under **registrant authority**… charged
to the registrant's tenant"; synthesizes `Principal { subject: Some(owner) }`, checks/debits the
owner's quota). Spec: `spec/draft-byrd-restact-protocol-00.md:~829-838` ("The hook runs through the
ordinary invocation path — **as the mutating caller**…"). `spec/concepts.md §6`, `CLAUDE.md`
(RESTACT_LIFECYCLE_HOOKS paragraph), and `scripts/lifecycle-test.sh:2-4` all say run-as-caller.
ADR-0035 (status still "accepted", no superseded marker) says caller-authority + data-plane-only;
ADR-0039 says registrant-authority + any-write + depth-capped recursion.

This is both a **spec-vs-code** divergence on the most security-sensitive question in the system —
*whose authority does attacker-uploadable hook code run with when another principal writes?* — and an
**ADR contradiction** with no supersession note. ADR-0035 itself admits "A malicious hook could…
exfiltrate a writer's identity/claims into an attacker-readable object," and combined with C1/C2 (the
hook holds the `object` capability and the ambient `identity` capability) a third party's `{id}`-bound
`onChange` hook auto-runs on every victim write and can read the victim's data/claims and `set-at`
them into an attacker-owned object. No test can distinguish the two authority models today
(`http_tests.rs:1465` notes "caller == registrant == anonymous").

I've grouped this as Critical because it is a documented-vs-implemented mismatch on an
authorization/billing boundary and feeds the C1/C2 escalation path. If a deliberate decision was made
to use registrant authority (ADR-0039), the severity of the *contradiction* drops once the draft,
concepts.md, CLAUDE.md, lifecycle-test.sh, and ADR-0035's status line are reconciled — but the
underlying confused-deputy exposure (C1/C2 via auto-fired hooks) remains.

**Fix:** Decide the authority model; mark the losing ADR superseded; rewrite draft §Events +
concepts.md + CLAUDE.md + lifecycle-test.sh to match; fix C1/C2 so the hook can never exceed caller
authority; add a two-principal hook test (owner ≠ mutating caller) asserting the chosen semantics.

---

# MAJOR

### M1 — Uploader sets per-verb fuel/memory/wall limits with no server-side ceiling, and `mem_mb` can integer-overflow **[verified]**

`host/src/management.rs:168-173`: `Limits { fuel: p.fuel.unwrap_or(d.fuel), memory_bytes:
p.mem_mb.map(|m| m*1024*1024).unwrap_or(d.memory_bytes), wall_clock_ms: p.wall_ms.unwrap_or(d.wall_clock_ms) }`.
The defaults are used only when a param is **absent**, never as an upper bound — a malicious upload can
self-grant arbitrarily large fuel/wall/memory budgets (`?fuel=…&wall_ms=…&mem_mb=…`). `m * 1024 * 1024`
on attacker-controlled `usize` overflows (panic in debug, wrap in release → metering bypass or spurious
OOM). Defeats the per-verb resource confinement that is central to the threat model. **Fix:** clamp each
limit to a configured ceiling (`min(requested, max)`); use `checked_mul` and reject on overflow.

### M2 — Uploader-set `wall_ms` + non-cancellable `spawn_blocking` + SSE timeout-exemption = thread/CPU exhaustion DoS

The single request timeout (`host/src/main.rs:301-333`) exempts **any** request with
`Accept: text/event-stream` (not just the SSE subscribe path), and when it does fire on a normal
request it drops the future but cannot cancel the `spawn_blocking` wasm work (`invoke.rs:23-26`), which
runs to its (uploader-chosen, uncapped — see M1) epoch deadline. A small burst pins the blocking pool;
with quotas unset (default) there is no per-tenant cap. **Fix:** scope the SSE exemption to the actual
subscribe path; clamp `wall_ms`; bound total in-flight wasm work independent of the HTTP request.

### M3 — Anonymous is a single shared identity → idempotency replay, async-op cross-read, and writable-by-anyone bootstrapped resources

`principal.label()` is the literal `"anonymous"` for every unauthenticated caller, and it is used as
the isolation key in three places:
- **Idempotency-Key** cache key `label\0route\0key` (`invoke.rs:74`) — anonymous client B reusing/guessing
  A's key on the same route gets A's cached action result and B's own side effect is skipped.
- **Async operation** owner + guessable sequential `op-N` ids (`invoke.rs:109,186-191,205-222`) — any
  anonymous caller can enumerate and read/cancel every anonymous-initiated operation.
- **Ownership**: `Subject::Owner.matches` is true when `subject == None && owner == "anonymous"`
  (`policy.rs:196-199`); all bootstrapped verbs/objects are anonymous-owned. With auth *enabled* but no
  mandatory perimeter, an unauthenticated attacker still matches `owner` and can
  `PUT /v1/docs:renderHTML/code` (replace the renderer that runs for all doc views), or PUT/DELETE any
  anonymously-uploaded resource.

**Fix:** don't treat anonymous as one principal for replay/ownership (per-request nonce, or disable
idempotency/op-access for anonymous); treat the anonymous identity as un-ownable for writes, or require
auth for any mutation once a secret/OIDC is configured.

### M4 — Concurrent requests with the same Idempotency-Key both execute (no single-flight)

`invoke.rs:75-88`: lock → `get(ck)` miss → drop lock → run side effect → re-lock → `insert`. Two
concurrent requests with the same key both miss and both run — exactly the double-submit case the header
exists to prevent. **Fix:** insert a "pending" placeholder under the lock before dispatch; make the
second request wait/replay.

### M5 — SSE subscriptions are unbounded and the event kill-switch is incomplete

SSE streams have no max count and no max duration and are exempt from the only timeout
(`main.rs:843-865`, 308-330); `tower`'s concurrency limit releases its permit when the streaming
*response* is produced, so it doesn't bound stream lifetime. Anonymous callers can subscribe to any
public-readable topic. Separately, `RESTACT_DISABLE_EVENTS` suppresses only the discovery token and
host auto-publish — the **SSE endpoint and the guest `event.publish` capability stay live**
(`main.rs:896-901`, `wasm_exec.rs:685`), violating the "optional features are discovery-gated"
invariant. The doc comment claiming the timeout layer "recycles" SSE streams is false. *(moo-demo)*
**Fix:** cap concurrent subscriptions + impose a max stream duration; gate the SSE branch and guest
publish on the same flag that suppresses the discovery token.

### M6 — The draft has not been updated for the implemented eventing (ADR-0039) or function input (ADR-0021)

The draft still says the event-publish capability and subscription resources are "reserved for a future
profile," yet `wit/event.wit`, the `event-subscriptions` discovery token, host auto-publish, the SSE
endpoint with `Last-Event-ID` replay, and `?event=deny` all ship — none specified. Likewise GET-function
input (`?input=` body-wins, the `query-input` token) ships but appears **nowhere** in the draft (the
draft defines input only for actions). The conformance suite tests both against draft sections that do
not exist. A second implementer cannot build either feature from the spec. **Fix:** add the eventing
increment (publish interface, topic semantics, SSE negotiation + read-ACL gate + replay) and the
function-input paragraph to the draft.

### M7 — The deployment / verb-declaration wire surface is unspecified, so the conformance suite only runs against the reference host

The only spec'd upload path is `PUT …:verb/code`; the conformance suite deploys exclusively via
`POST /v1/modules?verb=…&kind=…&calls=…&fuel=…&object=deny&lang=…&produces=…` — a format that appears
nowhere in the draft (the suite calls it "our host's upload shim"). Many optional checks deploy
**inline** (not in the `setup()` that `RESTACT_CONFORMANCE_NO_SETUP=1` skips), so they cannot pass on a
non-reference server; `fixture()` even `exit(2)`s the whole run if `RESTACT_FIX_*` is unset. How a
deployer declares kind, the call graph, limits, capability grants, and the response media type
(`produces` — the invocation Content-Type is never specified in the draft) is normative-by-implementation
only. The claim "the same verb runs unchanged on any server" fails at deploy time. **Fix:** normatively
specify at least one deployment profile and route all conformance deploys through it (or make every
fixture deploy probe-and-skip).

### M8 — `PUT …:verb/code` cannot create a verb (404); the only create path is the unspecified `/v1/modules`

Spec: the `code` property is "create/replace" and a property write "defines (or overrides) the verb."
Code (`management.rs:340-349,498-504`; `wasm_exec/manage.rs:45-67`): `property_op` requires the verb to
already resolve, else 404 "create it via POST /v1/modules." Creation is only possible through the
out-of-band endpoint that the draft and the x-restact schema don't describe. **Fix:** implement
create-on-PUT for `:verb/code`, or document the modules endpoint normatively.

### M9 — Data-plane method semantics diverge from REST and from the draft

`PUT /v1/<obj>` **merges** (never removes absent keys — i.e. PATCH semantics under PUT)
(`data_plane.rs:3-6`, `wasm_exec/data.rs:316`); `PATCH` and `POST` on a bare object are **405** unless
an accessor verb happens to be deployed; collection `GET` returns the object's own attrs, never a member
listing. The draft says PUT replaces, PATCH partial-updates, POST creates a subordinate resource. The
conformance suite then *mandates* the 405 (CORE/ADDR-01), over-constraining beyond the spec. **Fix:**
reconcile the data-plane method set + success codes in the draft and the suite, and either implement
replace-PUT/PATCH or document merge-PUT as the reference behavior.

### M10 — Native representation is `application/json` with no system fields

`GET /v1/<obj>` returns a bare string-map as `application/json`; the draft says the media type is
`application/restact+json` with system fields `$name`/`$uid`/`$create_time`/`$update_time`/`$links`
(at minimum a `self` link)/`$verbs`. `read_object` strips every `$`-prefixed key and none of these are
ever generated. (The draft is also internally contradictory: line 461 says the representation "remains
free of `$`-prefixed fields.") HATEOAS discovery and the IANA media-type target have no implementation.
**Fix:** emit `application/restact+json` + at least `$links.self`/`$verbs`, or revise the draft to mark
system fields optional and fix the contradiction.

### M11 — The declared call graph cannot distinguish action edges from function edges

`UploadParams.calls` is a flat comma-separated id list (`management.rs:174-181`); `allowed_calls` is a
`HashSet<String>` with no kind; discovery synthesizes each edge's `kind` from the callee's *current*
deployed kind (`discovery.rs:159-167`, default "action"). Composition rule 5 ("a call to an action MUST
be declared as an action call, distinguishable from a function call") and the x-restact `callEdge.kind`
field are therefore unenforceable/fabricated. **Fix:** accept and persist per-edge kinds at deploy;
validate function callers declare only function edges.

### M12 — Discovery is simultaneously a MUST and a SHOULD; feature tokens are unregistered and the schema is delegated to an unpublished document

§Conformance says a conformant server MUST publish discovery; §Discovery says it SHOULD. The schema is
"defined by the companion OpenAPI extension and is not fixed in this version," and the feature tokens
that the entire optional-feature model rests on are scattered through prose with several used only by the
suite (`code-management`, `composition`, `async-operations`, `conditional-requests`, `source-languages`,
`query-input`) — and §IANA registers no feature-token registry. The central extension point is
unversioned and unregistered. **Fix:** make discovery a MUST (or define a no-discovery class), fix a
minimal normative schema, and add a "REST/ACT Feature Tokens" registry to §IANA seeded with every token.

### M13 — The authorization policy is underspecified for interop

The draft promises the simple profile "expands to canonical rules by a **defined mapping**" — no mapping
is given anywhere; the canonical policy has no wire format; `role:`/`group:` "matches a role/group claim"
without naming *which* JWT claim; evaluation is described as "deny-overrides with default-deny" but the
reference implements per-action OR-lists with no deny rules. Two implementations cannot exchange or
evaluate policies identically. ADR-0007's own consequences list says the draft must define these.
**Fix:** define the canonical policy schema, the exact profile expansion, deterministic claim binding,
and how a deny-rule-free subset advertises itself.

### M14 — The guest WIT contract is not normative, and the "frozen" `rest-act:plugin@0.1.0` package has been additively mutated three times

"Write a verb once; run it anywhere" requires the WIT worlds to be part of the spec; they exist only as
repo files + registry prose. ADR-0023 made `0.1.0` "gain an interface without a version bump" as an
explicit exception — and the same exception was then repeated for `identity` and `event`, so
`rest-act:plugin@0.1.0` denotes different interface sets by host vintage with no negotiation
mechanism. A component targeting `plugin-object-compose-event` fails to link on an older conformant host
with no pre-upload way to detect it. **Fix:** publish the WIT package as a normative appendix bound to
feature tokens; define the additive-evolution/advertisement policy.

### M15 — Async operations underspecified; the reference's choices are unwritten

The draft defines `202 + Location`, a `done` boolean, polling, and DELETE-cancel — but not *who* elects
async, the state model, retention, or access scoping. The suite requires `Prefer: respond-async` (a
header the draft never mentions), DELETE-cancel → 200, and owner-scoped 404 — none specified. The
cross-principal op-id probing decision (404 vs 403) is left open while the suite enforces one answer.
**Fix:** specify the opt-in, server-elected rules, operation fields/states, retention, and the
owner-scoping/404 rule.

### M16 — Unauthenticated discovery enumerates every tenant's verbs, routes, ACL matchers, and property defaults

`GET /.well-known/restact` takes no auth and renders descriptors for **all** deployed verbs, including
full routes, capability manifests, declared call graphs, and `dataProperties` with each property's
`default` value and read/write ACL tokens (`discovery.rs:13-101,191-202`). The per-verb `:meta` channel
is read-gated, but the global doc exposes the same data ungated — cross-tenant reconnaissance, and any
secret placed in a property `default` leaks. **Fix:** filter discovery to the caller's
readable/executable verbs, or omit owner-sensitive fields from the unauthenticated document.

### M17 — Reserved-name and `{id}`-pattern grammar gaps make bound verbs and accessor names non-interoperable

(a) §Addressing bans `get/list/create/update/delete` as verb names but §Active Properties reserves
`get/list/create/update/**set**/delete` as accessors — `set` is missing from the ban list, and a literal
reading makes deploying a `:get` accessor a violation; the `on*` hook reservation scope is unstated.
(b) The `{id}` wildcard is load-bearing (every entity-bound verb, ADR-0029 specificity) but `{`/`}` are
not in the act-path ABNF, there is no pattern grammar, and whether `%7Bid%7D` decodes to the wildcard or
a literal object named `{id}` is undefined (a shadowing/security question). The host accepts `%7Bid%7D`
and validates **no** verb-name grammar at deploy (`wasm_exec/deploy.rs`), so it can deploy names that
make its own discovery document violate the x-restact schema. **Fix:** add a pattern ABNF + deploy
encoding rule; align the reserved-name lists; validate the route at upload.

### M18 — Conformance coverage holes: advertised features untested, runs-as-caller skipped by default, key scripts not in CI

Five advertised tokens have **zero** behavioral checks — `object-policy` (only the read-back channel is
tested, not enforcement), `caller-identity`, `active-properties`/`bare-path-accessor-dispatch`/
`set-list-accessors` (dispatch behavior), and `object-binding` (OPT/OBJBIND-01 only validates the
discovery string, not gate/cascade). The mandatory-core **runs-as-caller** rule is skipped unless
`RESTACT_TOKEN_ALICE/BOB` are set. `scripts/{persistence,quota,isolation}-test.sh` — the only coverage
for store back-compat, the quota fail-closed gate, and **worker-boundary fuel debiting** — are run by
neither CI nor `make suites`. Live SSE/event delivery has no test at all (the conformance comment
delegates it to the demo that was split out). The project treats tests as the source of truth, so these
gaps directly define what "conformant" means. **Fix:** add behavioral checks per advertised token; add
the three scripts to CI; add an SSE delivery + replay test; make a minimal authz check part of the
default run.

---

# MODERATE

**Auth / authz edges**
- **OIDC on a custom header falls open to anonymous** instead of 401 when the token is invalid and HS256
  isn't also present (`main.rs:687-721`, `oidc.rs:124-126`) — contradicts the stated fail-closed intent.
- **Trusted forwarded-identity header is consulted first** with no source-IP/secret binding and silently
  wins over OIDC/HS256 (`main.rs:683-686`); spoofable if restact is ever reachable off the trusted proxy.
  No warning when configured alongside OIDC.
- **`final` (write-once) is checked against the stale per-invocation snapshot** in the buffered capability
  path and never re-checked under the lock in `persist_object_data` (`props.rs:91-100`, `wasm_exec.rs:402-406`)
  — two concurrent `object.set`s can both write a `final` property (the data plane re-checks; the
  capability doesn't).
- **Per-property policy actions (`read-code`/`write-code`/`manage`) are not implemented** — one coarse
  read/write pair gates all verb properties (`policy.rs`); a policy can't expose `meta` while hiding `code`.

**Concurrency / consistency**
- **Quota is check-then-act with no reservation** (`quota.rs:44-63`, `wasm_exec.rs:1005-1016`) — up to
  `RESTACT_MAX_INFLIGHT` (256) concurrent requests per tenant overshoot the cap before the breaker trips.
- **Lifecycle-hook compute is unmetered under process isolation** (`process_exec.rs:141-143` strips the
  worker quota; hook fuel isn't added to `consumed_fuel`) — in-process charges the registrant, isolated
  charges no one (backend divergence + denial-of-wallet). *(moo-demo)*
- **If-Match is silently ignored on data-plane DELETE and on actions/accessor-PATCH** (`data_plane.rs:214-233`,
  `main.rs:1068-1084`) though `consistency: conditional` is advertised — last-writer-wins data loss.
- **If-Match PUT is a non-atomic check-then-write** (`data_plane.rs:176-200`) — concurrent writers both
  passing `If-Match: E` both write; one update lost despite correct use of the protocol.
- **Async-operation results can be silently lost** when `BoundedMap` FIFO-evicts a still-running entry
  (`app_state.rs:43-53`) — the side effect ran but the client gets 404 forever.

**DoS / resource hardening**
- **wasm deploys are unmetered and unbounded** (`management.rs:223-280` meters only the source path) —
  repeated `Component::from_binary` compiles + content-addressed blobs + O(n) manifest rewrite, no
  per-tenant verb/object/disk cap.
- **Guest table growth is unbounded** (`table_growing` always returns `Ok(true)`, `wasm_exec.rs:454-461`);
  only the pooling allocator caps it — on the on-demand fallback (`deploy.rs:41-48`) a malicious component
  can exhaust host memory via `table.grow`.
- **`object.shape`/`get_at` do O(N) store I/O per host call that fuel doesn't account for**
  (`wasm_exec/data.rs:470-498`) — a guest loop amplifies disk I/O; worsened by uncapped `wall_ms` (M2).

**Error / header / status correctness**
- **412 vs 409 code collision:** PUT `:code` If-Match failure returns 412 + `restact_code:"conflict"`
  (`management.rs:437-444`) while the data plane uses `"precondition-failed"`, and `http_util.rs:81` maps
  `"conflict"` → 409 — same condition, two codes, one mispaired with its status.
- **401 responses omit `WWW-Authenticate`** (`http_util.rs:111-118`) — required by RFC 9110/6750, which
  the draft references normatively.
- **Data plane accepts only string-valued properties** (`data_plane.rs:156-168`) — the draft's native
  representation is an unrestricted JSON object; this v1 restriction is only in concepts/ADRs.
- **OPTIONS doesn't discover the `props` verb property (404)** and reports no property names anywhere
  (`management.rs:622-638`) though the draft mandates OPTIONS as the property-discovery channel.
- **Object listing emits `"properties": 0`** for owner-visible empty objects (`object_list.rs:107-118`),
  which the draft forbids ("always at least one"; fully-unreadable objects MUST be omitted).
- **auto-create binding doesn't apply to property writes** — `PUT …:verb/code` shadowing onto a missing
  object is refused 409 (`management.rs:355-385`) where the spec says it must materialize the object.

**Spec underspecification / logic**
- **No cache-correctness story for GET functions reading mutable, ACL-filtered state** — "MAY be cacheable"
  with no `Cache-Control: private`/`Vary`/validator guidance; an intermediary can serve one caller's
  ACL-filtered representation to another, and stale state indefinitely. "Function" (side-effect-free) is
  conflated with "pure/stateless."
- **`set-at` "commits at the call" contradicts atomic-invocation** consistency (draft §542 vs §780) — is a
  foreign `set-at` rolled back on trap or not? Action `If-Match` against a multi-object verb is undefined.
- **`restact_code` values are unregistered** and §IANA defines no error-code registry — `object-binding`
  (409), `invalid-filter` (400), the kind/method-mismatch 405, and the 400-vs-422 split for `invalid-input`
  are all unspecified.
- **Pagination naming is inconsistent** within the draft (`pageSize`/`pageToken` in §object-listing vs
  `page_size`/`page_token` in §collections, with snake_case `read_mask` on the same endpoint); token
  opacity/lifetime/mutation semantics undefined.
- **Idempotency underspecified** — no retention requirement, no key scope, no payload-mismatch rule; the
  suite's REC/IDEM-01 (replay despite a different body) contradicts the cited IETF idempotency-key draft.
- **Colon encoding, percent-decoding order, and case sensitivity are unspecified** — `%3A` is a legal name
  char while `:` is the verb separator, so parsing MUST precede decoding, but the draft never says so
  (request-smuggling / reserved-name-bypass surface).
- **Anonymous-principal semantics are absent from the draft** (single shared identity, anonymous-as-owner,
  the ADR-0034 denial-of-control transfer hazard) though they are load-bearing for `$policy`/ACLs/binding.
- **Cross-server composition has no loop-prevention or budget propagation** — each remote hop starts a
  fresh fully-budgeted tree and intra-server cycle detection can't see A→B→A across servers (distributed
  amplification).
- **Ambient identity + auto-fired hooks/accessors vs the §security cross-principal MUST** — under
  caller-authority hooks, a third party's auto-run verb reads the writer's `subject`/`roles`/`claim`; the
  acknowledged exfiltration risk and its coupled-mode mitigation are not in the draft.
- **The `@` namespace is tri-state** (permitted in names / reserved for annotations / internal storage);
  the reference's security-motivated rejection of `@`-prefixed paths is not normative, so a second
  implementer reintroduces the demonstrated ACL-bypass.
- **The capability model doesn't hold for the JS/Python tiers** — the executing component is the shared
  runner that imports everything; the per-script grant/declaration mechanism (`?object=deny`, `calls=`) is
  reference-only and the "statically inspectable manifest" property silently doesn't apply.

**Registries / ADR hygiene**
- **Registries lag/overclaim:** `rest-act:plugin/event` listed "reserved" though shipped;
  `text/x-rust` listed as upload-compiled though server-side compilation is explicitly deferred.
- **ADR-0035 not marked superseded by ADR-0039** (see C4); **ADR-0012's "dispatch default off" reversed by
  ADR-0031's "on by default"** with no amendment note.

**Docs / tests drift**
- **Events feature entirely undocumented outside the ADR** — `RESTACT_DISABLE_EVENTS`,
  `RESTACT_DURABLE_EVENTS`, `RESTACT_RENDER_PDF_WASM` appear in **no** doc; CLAUDE.md's env list and
  `docs/configuration.md` (which also omits `RESTACT_JS_RUNNER_SHA`/`ACCESS_LOG`/`OBJECT_BINDING`/
  `ACCESSOR_DISPATCH`/`LIFECYCLE_HOOKS`) are incomplete; no SSE section in `docs/http-api.md`.
- **`docs/development.md` tells users to conformance-test an arbitrary server** with a command that
  silently tests localhost instead (`conformance-test.sh:86-87` hardcodes `127.0.0.1:8080`).
- **No unit coverage for the events plumbing** (durable log, `event=deny` grant, disable suppression,
  worker republish) beyond the bare in-memory bus.
- **SDK lags the WIT contract:** no `event` feature, so `plugin-object-event*` worlds are unreachable from
  `restact-sdk`; the gap isn't tracked in DEFERRED.md.
- **Stale ADR-0030→ADR-0039 references** throughout the event-related code/comments (events.rs, event.wit,
  main.rs, discovery.rs, conformance, wasm_exec.rs).
- **README/wit-README/CLAUDE/examples-README stale:** README says "ADRs 0001–0024" (there are 41), omits
  the Python tier/events/CORS/accessors/SDK; wit/README + CLAUDE call `plugin-object-compose` the bound
  superset (it's now `plugin-object-compose-event`); examples/README documents 5 of 13 examples and says
  events are "deferred"; conformance/README's coverage/status sections are stale.
- **CORS allow-headers omits `last-event-id`** (`main.rs:449-451`), likely breaking cross-origin SSE
  resume; the comma-separated multi-origin branch is untested.
- **`spike-smoke.sh` aborts with "JA: unbound variable"** on a fresh checkout without either script runner
  (`set -u` + `JA` assigned only inside runner-gated blocks) — the documented skip path is broken, ~150
  later assertions never run.
- **`conformance-test.sh` exports empty-string tokens** when openssl is absent and the runner doesn't
  filter them, so AUTHZ checks **FAIL** instead of SKIP.
- **Conformance hook/event checks vanish (no SKIP record)** on a JS-less host, unlike the Python block.

---

# MINOR

- **Content-addressed blobs are not re-verified against their SHA on read** (`store.rs:475-488`) — including
  the JS/Python runner TCB; the `*_RUNNER_SHA` pin only guards registration.
- **Wall-clock (epoch) deadline is per-store, not shared across the composition tree** (`wasm_exec.rs:849`)
  — a depth-8 tree can run ~8× the per-verb wall-clock, bounded only by the request timeout.
- **`HOOK_DEPTH` thread-local can leak on a host panic** (`wasm_exec.rs:265-267`, no RAII guard) —
  permanently disabling hooks on a reused blocking-pool thread.
- **FsStore writes are rename-atomic but not fsync'd** (`store.rs:583-587`); corrupt state reads diverge
  (GET silently empty via `unwrap_or_default`, PUT hard-traps).
- **HS256 bearer parsing is case-sensitive** (`main.rs:717-720`, only `Bearer `/`bearer `) — `BEARER`
  silently falls through to anonymous (OIDC's `extract_bearer` is correct).
- **Lagging SSE subscribers silently lose events** (`RecvError::Lagged` dropped by `.ok()`,
  `main.rs:862-863`) with no gap signal.
- **Conditional-header parsing is inconsistent** — invocation/data-plane paths compare a single exact ETag
  (no list/`*`) while the `:code` path handles both (`invoke.rs:33`, `data_plane.rs:52`).
- **405 responses omit `Allow`; 201 module-upload omits `Location`; 429/408 omit `Retry-After`**
  (`http_util.rs`, `management.rs:281-289`).
- **`restact_verb` carries non-verb values** (bare object paths) on data-plane/listing errors
  (`http_util.rs:91-96`) — violates its spec definition.
- **GET `:verb/code` on an inherited definition omits the SHOULD-level defining-object header**
  (`management.rs:389-416`).
- **Discovery world taxonomy never reports the event worlds** even when the event capability is granted
  (`discovery.rs:128-158`).
- **`object_list`/`object-query` (`filter=`/`read_mask=`) has no unit-test coverage**; the ACL
  no-leak-oracle property is untested.
- **conformance `truncate()` can panic on a non-UTF-8 char boundary** (`conformance/src/main.rs:84-90`).
- **Weak whole-document substring assertions in spike-smoke** (e.g. `who:me` world checked against the
  whole discovery doc, line 575).
- **`quota-test.sh` proceeds without verifying the host started**; **spike-smoke uses `python3`
  unconditionally** for oversize fixtures while guarding it elsewhere.
- **Hardcoded macOS-arm64 rustup toolchain path** copied into ten scripts.
- **`auth-test.sh` covers only `role:`/`group:` matchers** — `scope:`/`claim:`/`sub:` have no black-box
  coverage.
- **DEFERRED.md stale** (Phase 5 shipped, "~84 assertions" seed); **"~77 assertions" count for spike-smoke
  is stale ~3.5×** (actual ~270) in CLAUDE.md/Makefile/development.md.
- **Editorial/cross-ref drift in the spec:** broken `{#consistency}` anchor (draft:543); "MOO lineage,
  {{terminology}}" points at a section that doesn't mention MOO; concepts.md parse rule permits an empty
  segment contradicting the ABNF; README ADR counts inconsistent; appendix claims §Limits has RECOMMENDED
  default values that aren't there (the spike-findings numbers were never carried in); OPTIONS "reports …
  properties" with no defined mechanism; no CORS paragraph in §Security despite browser-first positioning.

---

## Cross-cutting themes (the spirit of the project)

1. **The `object` capability is the heart of REST/ACT and the weakest link.** The whole pitch — verbs
   "act on the object's data, ACL- and scope-aware… a verb can never read or write what the caller could
   not" — is undermined by C1/C2: the capability does not mirror the data plane's `$policy` and
   registry-wide ACL enforcement. This is the highest-leverage fix; it also closes the C4 hook
   confused-deputy path. Make the capability literally call the same enforcement core as the data plane.

2. **Function purity is asserted but not enforced (C2).** "Safe, cacheable GET" is a headline promise that
   the engine doesn't keep. Until the kind is threaded through composition and the write capabilities, GET
   caching cannot be safely enabled.

3. **The spec has fallen behind the implementation by roughly a year.** Eventing, function input, accessor
   dispatch, object policy, the deployment wire format, the WIT contract, and the canonical policy mapping
   all exist in code but are absent, contradicted, or "reserved" in the draft — and the conformance suite
   references sections that don't exist and only runs against the reference host. For an internet-draft
   aspiring to second implementations, the spec/conformance pair is currently the biggest *adoption* risk,
   distinct from the security bugs.

4. **The default-open posture + "anonymous is one principal" is a recurring footgun** (M3) that surfaces in
   idempotency, async ops, ownership, and listing. The reference is built well for the authenticated
   multi-tenant case but ships defaults that quietly erase the isolation those features assume.

5. **Resource metering has systematic "after the fact" gaps** (C3 fuel pool, quota check-then-act, uncapped
   uploader limits, unmetered deploys, untracked host-side I/O) — each individually bounded, but together
   they weaken the denial-of-wallet story the project leans on against malicious uploads.

## Suggested order of work

1. **C1/C2** — unify the `object` capability with the data-plane enforcement core (read & write).
2. **C2 (purity)** — thread invocation kind through compose + deny writes to functions.
3. **C3 + M1/M2** — reserve composition fuel on entry; clamp uploader limits; fix the SSE timeout exemption.
4. **C4** — decide and reconcile the lifecycle-hook authority model across code, draft, ADRs, docs, tests.
5. **M3/M4** — isolate anonymous callers for idempotency/operations; add idempotency single-flight.
6. **Spec catch-up (M6/M7/M12/M13/M14)** — eventing, function input, deployment profile, feature-token +
   error-code registries, policy mapping, normative WIT — plus the conformance checks for the five
   advertised-but-untested features (M18).
