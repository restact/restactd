# REST/ACT MOO — design notes

A LambdaMOO-style world built to use the REST/ACT specification **as idiomatically as possible**:
every MOO object is a real REST/ACT object (a noun), every action is a real verb, and every game
mutation is a genuine `GET`/`PUT`/`POST` against the object it concerns — with authorization enforced
by the host, not the game code.

## Objects are nouns; verbs are inherited down a prototype hierarchy

Each MOO object is a REST/ACT object addressed under a **prototype subtree** keyed by its kind, so the
host's ancestor-walk verb resolution does real work (the central MOO idea — `$room`/`$thing`/`$player`
prototypes with per-instance override — and REST/ACT's most distinctive core feature):

```
moo/room/{id}     rooms                     (data: name, description, class, …)
moo/thing/{id}    things & creatures        (data: name, description, class, aura, …)
moo/exit/{id}     exits                     (data: name, source, dest, location)
moo/u/{subject}   players                   (data: name, subject, class, location)
events            the shared event stream   (data: log:<room> ring buffers)
registry          the id allocator          (data: next)
meta              world config              (data: spawn, firstRoom, secret)
```

A player's object path is **derived from their bearer subject** (`moo/u/<subject>`), so there is no
central subject→id map: `caller.subject()` *is* the key, and the player is the first-writer/owner of
their own object.

### Inheritance & override (ADR-0005)

A **generic base verb on the `moo` collection** is inherited by every object beneath it; a
more-specific definition **overrides** it. Crucially, override is by **depth** (within one path depth
literal-vs-wildcard is not disambiguated), so base verbs live on collections and overrides on
deeper/literal paths:

| definition | depth | applies to | demonstrates |
|---|---|---|---|
| `moo:look` (generic) | 1 | every object | the inherited base |
| `moo/room:look` | 2 | all rooms | a **prototype override** |
| `moo/thing/1005:look` | 3 | the notebook only | a **per-instance override** |

Each `look` returns a `via` field naming the definition that handled the call, so the client shows the
resolution at work (`⟐ moo/thing/1006 → resolved moo:look`). The mutating verbs live on their natural
prototype, and one verb is **bespoke to a single object**:

| verb | kind | bound to | what it does |
|------|------|----------|--------------|
| `moo:look` | function (GET) | every object (base) | render name/description; overridden by `moo/room:look`, `moo/thing/1005:look` |
| `moo:examine` | function (GET) | every object (base) | detailed view — **authored in Python** (ADR-0025); reads the inherited `aura` default (ADR-0031) |
| `moo/thing:take`, `moo/thing:drop` | action (POST) | a thing | move the thing (self-write its `location`) |
| `moo/thing:put` | action (POST) | a thing | `put <thing> in <container>` — `verb dobj prep iobj`, get-at on a 2nd object |
| `moo/thing:give` | action (POST) | a thing | `give <thing> to <player>` |
| `moo/thing:ritual` | action (POST) | a thing | a slow task invoked **async** (`Prefer: respond-async` → 202 + poll) |
| `moo/thing/1007:poke` | action (POST) | **one object** (the cockatoo) | a **bespoke per-object verb**, discovered + dispatched at runtime |
| `moo/u:go` | action (POST) | a player | move yourself (self-write your `location`) |
| `moo:recycle` | action (POST) | every object (base) | **admin**, `exec=owner` (wizard-only) |
| `moo/u/<you>:onChange` | action (POST) | your player | **lifecycle hook** (ADR-0039) — reactive profile; runs as you when your object is written |
| `events:post` / `events:feed` | action / function | `events` | append to / read the per-room event stream |
| `registry:allocate` | action (POST) | `registry` | hand out a fresh object number |
| `moo:parse` | function (GET) | `moo` | tokenize a command line (pure) |
| `meta:config` | function (GET) | `meta` | read world config; carries meta's property ACLs |

The remaining MOO commands need **no verb at all** — they are plain noun operations:

- **describe / rename** → `PUT /v1/moo/<kind>/{id}` (edit the noun's data; owner-gated).
- **create** → `registry:allocate` (a number) then `PUT /v1/moo/thing/<n>` — the client picks the
  prototype subtree, which selects the verbs/properties the new object inherits; you become its owner.
- **dig** → `registry:allocate` ×3 then `PUT` the `moo/room/<n>` + two `moo/exit/<n>`.
- **look-with-contents / inventory / who** → `GET /v1?filter=location=<room>` (the object query).

## The three techniques (no host change needed)

An earlier version of this demo concluded a per-object design was *impossible* given two host facts —
`compose` matches its allowlist by **exact string** (so `moo/{id}:look` can't be a dynamic compose
target) and the `object` capability can only **write its own bound object**. Both are escapable:

1. **Self-mutation verbs.** Every action writes only the object it is bound to. `go` is bound to the
   *player* and sets the player's own `location`; `take`/`drop` are bound to the *thing* and set the
   thing's own `location`. No verb ever writes a second object.
2. **A fixed `events` verb for the one shared effect.** Cross-cutting **chat** goes through the single
   fixed-name `events:post`, which **publishes** (the gated `event.publish` capability) to the room
   topic — or, for a private `page`, to the recipient's own player topic. It is reached directly by
   say/emote/page and as an **exact** compose target by take/drop's system narration
   (`compose('events:post', …)`, satisfying the allowlist). (Movement doesn't use it — see *Lifecycle
   hooks + SSE* below; it became a real host event.)
3. **Parse, don't dispatch.** The command line is parsed by the `moo:parse` *function*, but the client
   then resolves nouns against the live graph (`GET /v1?filter=…`) and issues the real per-object
   REST/ACT call. Every mutation is a genuine `GET`/`PUT`/`POST` — the most RESTful framing — instead
   of a server-side compose to a dynamic route (which the exact-match rule forbids anyway).

## Lifecycle hooks + SSE: movement and the reactive profile (ADR-0039)

The host stays **general** for REST/ACT — it knows nothing about rooms, movement, or "looking." It
ships only the domain-agnostic data-plane lifecycle hooks `onCreate`/`onChange`/`onDelete` (fired on
any object write) plus the gated `event.publish` capability and SSE on the topic path. The MOO-specific
behaviors are built **on top**, at the verb layer:

- **Movement presence** is the `go` verb's own job. `go` **self-writes its `location`** (a real move),
  then itself **publishes** `onLeave` on the old room and `onEnter` on the new one (topic = the room's
  object path) via `event.publish`. Clients **tail the room topic over Server-Sent Events**
  (`GET /v1/<room>` with `Accept: text/event-stream`), so presence is *pushed* — no polling, and no
  MOO concept baked into the host.
- **The reactive profile** is a general `onChange` hook a player deploys on their *own* object: the
  host fires it (as them) whenever that object is written. Run under **registrant authority** — as the
  hook's **owner**, not whoever triggered the write — so it may act as them while the trigger's
  authority never leaks in. The host bounds it (synchronous, fire-and-observe so a hook failure never
  fails the trigger; a `MAX_HOOK_DEPTH` loop cap; the registrant's quota) and **auto-publishes** every
  write to the object's topic so subscribers see mutations even with no hook deployed.

**Chat** rides the same SSE path: the `events:post` verb calls the gated guest `event.publish` (both
runners expose it) to publish say/emote/system to the room topic and a private `page` to the
recipient's own player topic — so the demo polls nothing. (`?event=deny` withholds the capability;
under process isolation the worker's publishes are captured and republished by the parent — ADR-0039.)

## Host change 1: AIP-160 query on `GET /v1` (ADR-0038)

The single primitive a per-object world genuinely lacks is the ability to ask *"what is in this
room?"* A verb cannot enumerate objects, and `GET /v1` (ADR-0028) returned only paths and property
*counts*. So `GET /v1` was extended with **`filter=key=value`** (AIP-160) and **`read_mask=a,b`**
(AIP-161, returning the values) — completing an AIP alignment ADR-0011 already commits to. It is
additive, discovery-gated (`object-query`), and ACL-safe by construction: both refinements run over
the *same* per-property read-ACL filter the data plane applies, so they can never reveal a value
`GET /v1/<obj>` would withhold. See `spec/decisions/0038-object-collection-query.md`.

## Host change 2: lifecycle hooks + event subscriptions (ADR-0039)

To make movement and the reactive profile expressible (above), the host gained the **general**
`onCreate`/`onChange`/`onDelete` lifecycle hooks (fired under registrant authority, depth-capped,
auto-publishing), the gated `event.publish` capability, and SSE on the topic path — implementing
ADR-0014, additive, optional, discovery-gated (`lifecycle-hooks`/`event-subscriptions`), and
conformance-tested. Note this reconciles `main`'s ADR-0035 (CRUD hooks): the registrant-authority +
depth-cap + auto-publish mechanics here win. The MOO-specific enter/leave/look live in the demo, not
the host. See `spec/decisions/0039-lifecycle-hooks-and-events.md`.

## Host change 3: property-value inheritance + async owner-scoping (ADR-0040 / main ADR-0031)

Two small, additive host changes complete the showcase:

- **Property-value inheritance** (feature `property-inheritance`): a property declared with
  `inherit: true` inherits the nearest ancestor's value, then its `default`, when an object has stored
  no value of its own — backing `object.get`/`get-at` and the data-plane representation. A default on a
  prototype is inherited by every descendant until one overrides it — the MOO data model (`aura` here),
  expressed through REST/ACT's existing resolution rules. Conformance-tested (`OPT/PROPDEF-01`). (This
  branch's original bare-`default` variant, ADR-0040, was folded into `main`'s richer ADR-0031.)
- **Owner-scoped async operations**: the `Prefer: respond-async` path already existed; it now records
  the starting principal and a quota pre-check, and poll/cancel are owner-scoped (a non-owner sees a
  404), so the sequential `op-N` id is not a cross-tenant handle. Conformance-tested
  (`AUTHZ/ASYNC-OWNER`).

## The threat model, made visible — the adversary's sandbox

REST/ACT exists because uploads are **untrusted, possibly malicious, from day one**. The `⚠ Sandbox`
card in the client deploys deliberately hostile verbs through the ordinary `@program` path and shows
the host containing each, surfacing the actual status + `restact_code`: an infinite loop → `429`
(CPU/epoch metering), a memory bomb → killed, `fetch()` → `undefined` (deny-by-default, no ambient
authority), host APIs → `undefined`, an **undeclared** compose → refused (the allowlist), and a read of
the wizard's secret → `null` for a player but the value for a wizard (per-property ACL × runs-as-caller).
The per-call limits are shown live from discovery's `defaultCapabilities`. This turns the otherwise-
invisible sandbox into the demo's most persuasive moment.

## Authorization — declarative and host-enforced

The demo leans on four distinct, faithful mechanisms (a key subtlety: in a *declared* property ACL,
`owner` means the **verb-declarer's** owner, fixed at deploy — not the object's per-instance owner;
so per-creator ownership comes from *undeclared* props instead):

- **Per-creator ownership** (undeclared props + first-writer-owns): you may `PUT`-edit only objects
  you created. A non-owner `PUT /v1/moo/{id}` → **403**. (You can describe your own lantern, not the
  wizard's room.)
- **Role-gated writes** (declared `write:[role:wizard]` on `meta`): only a `role:wizard` bearer may
  change world config (`spawn`, `firstRoom`). A player → **403**.
- **Role-gated reads** (declared `read:[role:wizard]` on `meta.secret`): the secret is filtered out of
  a player's `GET /v1/meta` *and* their `GET /v1` listing (listing ⊆ readable), visible only to a
  wizard.
- **Verb exec policy** (`exec=owner` on `moo/{id}:recycle`): the host refuses execution by a
  non-wizard before the code runs → **403**.
- **Registrant authority** (lifecycle hooks, ADR-0039): an `onChange` hook runs as the **hook's owner**,
  not whoever triggered the write — so your reactive profile acts as you, and a visitor can never make
  it do what *they* couldn't. This generalizes runs-as-caller to runs-as-*registrant*.

Roles come from the JWT: the wizard token carries `roles:["wizard"]`, which the host maps to
`Principal.roles` and the `role:wizard` matcher checks. Identity threads through `compose` unchanged,
so a composed `events:post` still runs as the original caller. Where a verb must self-guard (the verb
path does not auto-gate undeclared writes by object-owner), it uses the ambient identity capability in
code — e.g. `go` checks `caller.subject()` against the player object's stored `subject` so you cannot
move another player.

## Request flow (example: "go north")

```
type "go north"
  client: GET /v1/moo:parse?input=go north        -> {verb:"go", dobj:"north"}
  client: GET /v1?filter=location=moo/1001         -> find the exit named "north" (moo/1003)
  client: POST /v1/moo/u/ari:go   body "moo/1003"  (action, runs as Ari)
            go: checks caller owns this player; reads exit dest via get-at;
                self-writes own location, then PUBLISHES (event.publish)
                onLeave(moo/1001) + onEnter(moo/1002) on the two room topics
  client: GET /v1/moo/1002:look + GET /v1?filter=location=moo/1002   (render the new room)
SSE:  others tailing moo/1002 (EventSource) receive onEnter -> "Ari arrives" (pushed)
```

## Seeding & language tiers

`tools/import-core.mjs` parses the LambdaMOO DB into the legacy `seed/world.json`; `tools/to-objects.mjs`
transforms that into **per-object records** (`seed/objects.json`). `scripts/seed.sh` then drives only
the documented REST/ACT surface — `POST /v1/modules` (deploy the verbs, JS *and* Python),
`PUT /v1/moo/{id}:…/props` (declare meta's ACLs), `PUT /v1/<obj>` (seed each noun), and minted bearer
tokens (the wizard with `roles:["wizard"]`). The JavaScript and Python verbs run side by side under
the same capabilities, limits, and runs-as-caller identity — the language-agnostic story (ADR-0024/25)
made tangible. The `@program` panel makes this approachable: a one-click library of eight classic MOO
verbs (`wave`, `kick`, `guestbook`, `tally`, `parrot`, `mood`, `whoami`, `onChange` — the last a
general reactive-profile hook), each authored in **both** JavaScript and Python, with the editor swapping to the
matching tier when you toggle the language select (and leaving your code alone once you hand-edit it).

## Why this is a good REST/ACT demo

A MOO is the original "users program the running server" system — exactly the dangerous capability
REST/ACT exists to make safe. Here a player live-authors a sandboxed verb (JS or Python) onto an
object, it runs as them, is capability-confined and metered, and acts on real per-object data that is
itself a plain REST noun — with ownership, roles, exec policy, and **registrant authority** all
enforced by the host. The API **describes itself** (the verb catalog is read from discovery), verbs
are **objects you can read** (`@show`) as well as write (`@program`), and **your code runs when others
interact with your object** (lifecycle hooks pushed over SSE). The whole world is just objects, verbs,
events, and authorization, addressed over HTTP — and the same primitives generalize far beyond MOOs
(see [`README.md`](README.md) and [`COVERAGE.md`](COVERAGE.md)).
