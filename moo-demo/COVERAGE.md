# REST/ACT feature coverage — what the MOO exercises

The MOO exists to *demonstrate the REST/ACT protocol*, so this is the scorecard:
every shipped REST/ACT feature, mapped to where the demo uses it (or an honest note
on why it doesn't yet). "Where" cites a verb (`moo-demo/verbs/`), a client action
(`moo-demo/web/moo.html`), or a host check. See [`DESIGN.md`](DESIGN.md) for the
architecture and [`../spec/decisions/`](../spec/decisions/) for the ADRs.

## Core protocol (mandatory)

| Feature | In the MOO | Where |
|---|---|---|
| **Functions** `GET /v1/obj:fn` (safe/cacheable) | `look`, `examine`, `parse`, `events:feed`, `meta:config` | `verbs/look.js`, `verbs/examine.py` |
| **Actions** `POST /v1/obj:action` (side-effecting) | `go`, `take`, `drop`, `recycle`, `events:post`, `registry:allocate` | `verbs/*.js` |
| **Verb resolution / entity patterns** (`{id}`, ancestor walk) | one `moo/{id}:look` serves every room/thing/exit; `moo/u/{id}:go` every player | `seed.sh` deploy routes |
| **Capability confinement** (deny-by-default, no ambient authority) | every authored verb runs with no `fetch`/sockets/fs | `@program` panel; host-enforced |
| **Resource metering** (fuel/epoch/memory) | every verb invocation is metered; an infinite loop is killed | host (`429`/`408`/`507`) |
| **RFC 9457 errors** | `403`/`404`/`412`/`429` surface as Problem Details the client renders | `errline()` in `moo.html` |
| **Discovery** `/.well-known/restact` | the **live verb catalog** is rendered from it | `loadCatalog()` → the "Verbs" card |

## Shipped optional features

| Feature (token) | In the MOO | Where |
|---|---|---|
| **`data-plane`** (`GET`/`PUT /v1/<obj>`) | every object is a noun: `describe`/`rename`/`create`/`dig` are PUTs | `doDescribe`/`doCreate`/`doDig` |
| **`object-data-access`** (`object` cap: get/set/get-at) | verbs read/write their bound object; `go` reads the exit's `dest` via `get-at` | `_lib.js` `gp`/`sp`/`at`; `verbs/go.js` |
| **`object-listing`** (`GET /v1`) + **`object-query`** (`filter=`/`read_mask=`) | "what's in this room?", inventory, `who` | `q()` / `roomContents` in `moo.html` (ADR-0029) |
| **`caller-identity`** (`identity` cap) | `go` self-guards on `caller.subject()`; authored verbs greet the caller | `verbs/go.js`; `sub()` in `_lib.js` |
| **`composition`** (`compose` cap, declared call graph, shared budget) | take/drop's system narration composes the fixed `events:post`; the catalog shows each verb's **call graph** | `_lib.js` `post()`; the Verbs card |
| **`event.publish`** (gated guest capability, ADR-0030) | `events:post` publishes chat/system/page to the room or recipient topic — so chat is pushed over SSE, not polled; `?event=deny` withholds it | `verbs/events-post.js`; both runners expose `publish` |
| **`code-management`** (`POST /v1/modules`, `code`/`policy`/`meta`/`props`) | `@program` *writes* verbs; `@show` *reads* their code/policy/meta | `deployVerb` / `doShow` (ADR-0006) |
| **`source-languages`** (JavaScript + Python) | 11 JS verbs + `examine.py` run side by side under identical limits/caps | `verbs/*.js`, `verbs/examine.py` (ADR-0024/0025) |
| **`data-properties`** (declared scope/`final`/ACL) | `meta`'s `spawn`/`firstRoom`/`secret` carry `role:wizard` ACLs | `seed.sh` `meta:config/props` |
| **`conditional-requests`** (ETag / `If-Match` → 412) | `describe` reads the ETag and `PUT`s `If-Match`, so a concurrent edit is a clean `412`, not a silent clobber | `doDescribe` in `moo.html` |
| **idempotency** (`Idempotency-Key`) | `create`/`dig` send a key so a double-click doesn't mint duplicates | `doCreate`/`doDig` |
| **`lifecycle-hooks`** (`on<Event>` verbs, registrant authority) | movement fires `onEnter`/`onLeave`; a player's own `onLook` is the reactive profile ("your code runs when I look at you") | `verbs/go.js` (self-write → host hook); `@program` onLook default (ADR-0030) |
| **`event-subscriptions`** (SSE on the topic path) | presence is **pushed**: each client tails its room topic with an `EventSource` | `subscribe()` in `moo.html`; the "live" indicator |

## Authorization — four host-enforced mechanisms

| Mechanism | In the MOO | Where |
|---|---|---|
| First-writer ownership (undeclared props) | you may `PUT` only objects you created → non-owner `403` | data-plane; `verbs/go.js` self-guard |
| Role-gated ACLs (`role:wizard`) | only a wizard may set world config; `secret` is filtered from a player's reads/listing | `seed.sh` meta props |
| Verb exec policy (`exec=owner`) | `recycle` is wizard-only, refused before the code runs | `seed.sh` recycle deploy |
| Registrant authority (hooks) | an `onLook` hook runs as its **owner**, not the visitor who triggered it | host (ADR-0030); proven by the e2e |

## Not yet exercised (and why)

| Feature | Why not |
|---|---|
| **`async-operations`** (`202` + `/operations/{id}`) | MOO actions are fast and synchronous; nothing needs a long-running operation. |
| **Higher consistency levels** (atomic-invocation / transactional) | The host advertises `conditional`; world state is last-writer-wins per key, now guardable with `If-Match`. |
| **`active-properties`, `jsonapi`, schedules/subscription resources** | Reserved/optional protocol features the host doesn't implement; not needed by the demo. |

## How to verify

- `moo-demo/scripts/moo-smoke.sh` — black-box HTTP assertions over the whole surface above (incl. SSE replay, `If-Match`→412, `@show`, onLook).
- `node moo-demo/tests/moo-e2e.mjs` — two real browsers: multiplayer chat, live-authored verbs, the verb catalog, `@show`, the onLook reactive profile, and SSE presence.
- Host CI: `./scripts/conformance-test.sh` gates `lifecycle-hooks` / `event-subscriptions`
  (`OPT/HOOK-*`, `OPT/EVENT-SSE-GATE`, `OPT/EVENT-PUBLISH` — guest publish + `event=deny`) on both
  executor backends.

> Both scripting runners expose the guest `publish` capability, so a fresh checkout must build them
> once (`scripts/build-js-runner.sh` + `scripts/build-py-runner.sh`) before chat-over-SSE works.
