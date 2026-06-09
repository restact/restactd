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
| **Verb resolution — inheritance & override** (ancestor walk, ADR-0005) | objects live under prototype subtrees (`moo/room/{id}`, `moo/thing/{id}`, players `moo/u/<subject>`); the generic `moo:look` base is inherited by every object, `moo/room:look` **overrides** it for rooms, and `moo/thing/1005:look` **overrides** it for one object — each `look` returns a `via` the client surfaces | `verbs/look*.js`, `seed.sh` deploy routes |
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
| **`event.publish`** (gated guest capability, ADR-0039) | `events:post` publishes chat/system/page to the room or recipient topic, and `go.js` publishes movement presence — so it's pushed over SSE, not polled; `?event=deny` withholds it | `verbs/events-post.js`, `verbs/go.js`; both runners expose `publish` |
| **`code-management`** (`POST /v1/modules`, `code`/`policy`/`meta`/`props`) | `@program` *writes* verbs; `@show` *reads* their code/policy/meta | `deployVerb` / `doShow` (ADR-0006) |
| **`source-languages`** (JavaScript + Python) | JS verbs + `examine.py` run side by side under identical limits/caps; the `@program` panel ships a library of 8 examples (wave/kick/guestbook/tally/parrot/mood/whoami/onChange) **in both languages**, swapping source when you toggle the language select | `verbs/*.js`, `verbs/examine.py`, `EXAMPLES` in `web/moo.html` (ADR-0024/0025) |
| **`data-properties`** (declared scope/`final`/ACL) | `meta`'s `spawn`/`firstRoom`/`secret` carry `role:wizard` ACLs | `seed.sh` `meta:config/props` |
| **`property-defaults`** (declared `default`, inherited then overridden, ADR-0031) | `aura` is declared with a default on the root `moo:examine`, so every object inherits "an unremarkable presence." until it stores its own — read via `obj.get` and shown in the data-plane representation | `verbs/examine.py`, `seed.sh` `moo:examine/props` |
| **`async-operations`** (`Prefer: respond-async` → `202` + `/operations/{id}`) | `ritual` runs as a background operation the client polls to completion (the MOO forked/suspended-task analogue); operations are **owner-scoped** (a non-owner poll → 404) | `verbs/ritual.js`; `doRitual`/`pollOperation` in `moo.html` |
| **custom per-object verbs** (bespoke verb on one object) | the scarlet cockatoo carries its own `:poke` (`moo/thing/1007:poke`), discovered + dispatched against the direct object; poking a thing without `:poke` → 404 | `verbs/poke.js`; `tryOnObject` in `moo.html` |
| **full command grammar** (`verb dobj prep iobj`) | `put <thing> in <container>` and `give <thing> to <player>` use `moo:parse`'s prep/iobj and reason about a second object via `get-at` | `verbs/put.js`, `verbs/give.js`; `doPut`/`doGive` |
| **`conditional-requests`** (ETag / `If-Match` → 412) | `describe` reads the ETag and `PUT`s `If-Match`, so a concurrent edit is a clean `412`, not a silent clobber | `doDescribe` in `moo.html` |
| **idempotency** (`Idempotency-Key`) | `create`/`dig` send a key so a double-click doesn't mint duplicates | `doCreate`/`doDig` |
| **`lifecycle-hooks`** (general `onCreate`/`onChange`/`onDelete`, registrant authority) | a player's own `onChange` is the reactive profile ("your code runs when your object changes"); movement presence is published by `go.js` itself (a demo concern, not a host hook) | `@program` onChange default; `verbs/go.js` `event.publish` (ADR-0039) |
| **`event-subscriptions`** (SSE on the topic path) | presence is **pushed**: each client tails its room topic with an `EventSource` | `subscribe()` in `moo.html`; the "live" indicator |

## Authorization — four host-enforced mechanisms

| Mechanism | In the MOO | Where |
|---|---|---|
| First-writer ownership (undeclared props) | you may `PUT` only objects you created → non-owner `403` | data-plane; `verbs/go.js` self-guard |
| Role-gated ACLs (`role:wizard`) | only a wizard may set world config; `secret` is filtered from a player's reads/listing | `seed.sh` meta props |
| Verb exec policy (`exec=owner`) | `recycle` is wizard-only, refused before the code runs | `seed.sh` recycle deploy |
| Registrant authority (hooks) | an `onChange` hook runs as its **owner**, not whoever triggered the write | host (ADR-0039); proven by the e2e |

## The threat model, made visible — the adversary's sandbox

The headline of REST/ACT is that **uploads are untrusted, possibly malicious, from day one**. The
`⚠ Sandbox` card deploys deliberately hostile verbs through the ordinary `@program` path and shows the
host containing each — the otherwise-invisible defenses, made visible (the per-call limits are shown
from discovery's `defaultCapabilities`).

| Attack | Contained by | Outcome |
|---|---|---|
| infinite loop | per-invocation CPU/epoch metering | `429` budget-exhausted |
| memory bomb | memory limit | killed (`429`/`507`) |
| network egress (`fetch`) | deny-by-default capability confinement (no ambient authority) | `fetch` is `undefined` — `ReferenceError` |
| host/filesystem access | deny-by-default | `require`/`process`/`Deno` are all `undefined` |
| undeclared compose | composition allowlist | refused (`not-declared`) |
| read the wizard's secret | per-property ACL × runs-as-caller | `null` for a player; the value for a wizard (identity-aware) |

## Not yet exercised (and why)

| Feature | Why not |
|---|---|
| **Higher consistency levels** (atomic-invocation / transactional) | The host advertises `conditional`; world state is last-writer-wins per key, now guardable with `If-Match`. |
| **`active-properties`, `jsonapi`, schedules/subscription resources** | Reserved/optional protocol features the host doesn't implement; not needed by the demo. |

## How to verify

- `moo-demo/scripts/moo-smoke.sh` — 57 black-box HTTP assertions over the whole surface above (incl.
  inheritance/override `via`, property defaults, poke/put/give, async + owner-scoping, the sandbox,
  SSE replay, `If-Match`→412, `@show`, the onChange reactive profile).
- `node moo-demo/tests/moo-e2e.mjs` — checks in two real browsers: multiplayer chat, live-authored
  verbs, the inheritance marker, poke/examine-default, the async ritual, the sandbox containment, the
  verb catalog, `@show`, the onChange reactive profile, and SSE presence.
- Host CI: `./scripts/conformance-test.sh` gates `lifecycle-hooks` / `event-subscriptions`
  (`OPT/HOOK-*`, `OPT/EVENT-SSE-GATE`, `OPT/EVENT-PUBLISH` — guest publish + `event=deny`) on both
  executor backends.

> Both scripting runners expose the guest `publish` capability, so a fresh checkout must build them
> once (`scripts/build-js-runner.sh` + `scripts/build-py-runner.sh`) before chat-over-SSE works.
