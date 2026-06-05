# REST/ACT MOO — design notes

A LambdaMOO-style world built to use the REST/ACT specification **as idiomatically as possible**:
every MOO object is a real REST/ACT object (a noun), every action is a real verb, and every game
mutation is a genuine `GET`/`PUT`/`POST` against the object it concerns — with authorization enforced
by the host, not the game code.

## Objects are nouns; verbs bind to object patterns

Each MOO object is a REST/ACT object addressed under `moo/`:

```
moo/{id}          rooms, things, exits      (data: name, description, class, parent,
                                             aliases, location, source, dest)
moo/u/{subject}   players                   (data: name, subject, class, location)
events            the shared event stream   (data: log:<room> ring buffers)
registry          the id allocator          (data: next)
meta              world config              (data: spawn, firstRoom, secret)
```

A player's object path is **derived from their bearer subject** (`moo/u/<subject>`), so there is no
central subject→id map: `caller.subject()` *is* the key, and the player is the first-writer/owner of
their own object.

Verbs bind to **entity patterns**, so a single deployment serves every matching object via the host's
ancestor-walk resolution (`moo/{id}:look` answers `GET /v1/moo/1001:look`, `GET /v1/moo/1006:look`, …):

| verb | kind | bound to | what it does |
|------|------|----------|--------------|
| `moo/{id}:look`, `moo/u/{id}:look` | function (GET) | any object | render the object's own name/description |
| `moo/{id}:examine`, `moo/u/{id}:examine` | function (GET) | any object | detailed view — **authored in Python** (ADR-0025) |
| `moo/{id}:take`, `moo/{id}:drop` | action (POST) | a thing | move the thing (self-write its `location`) |
| `moo/u/{id}:go` | action (POST) | a player | move yourself (self-write your `location`) |
| `moo/{id}:recycle` | action (POST) | any object | **admin**, `exec=owner` (wizard-only) |
| `moo/u/<you>:onLook` | action (POST) | your player | **lifecycle hook** (ADR-0030) — author-it-yourself reactive profile; runs as you when looked at |
| `events:post` / `events:feed` | action / function | `events` | append to / read the per-room event stream |
| `registry:allocate` | action (POST) | `registry` | hand out a fresh object id |
| `moo:parse` | function (GET) | `moo` | tokenize a command line (pure) |
| `meta:config` | function (GET) | `meta` | read world config; carries meta's property ACLs |

The remaining MOO commands need **no verb at all** — they are plain noun operations:

- **describe / rename** → `PUT /v1/moo/{id}` (edit the noun's data; owner-gated).
- **create** → `registry:allocate` then `PUT /v1/moo/{newId}` (you become its owner).
- **dig** → `registry:allocate` ×3 then `PUT` the room + two exits.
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

## Lifecycle hooks + SSE: movement and the reactive profile (ADR-0030)

The most quintessentially-MOO behavior — *"when you enter my room / look at my object, my code runs"* —
is a host feature, not a client trick. A player's `go` verb **self-writes its own `location`**; the
host notices the change and **auto-publishes** `onLeave` on the old room and `onEnter` on the new one
(topic = the room's object path), and fires any `on<Event>` verb deployed there. Clients **tail the
room topic over Server-Sent Events** (`GET /v1/<room>` with `Accept: text/event-stream`), so presence
is *pushed* — the old `compose('events:post', "X arrives")` hand-roll is gone.

Hooks run under **registrant authority**: an `onLook` verb a player deploys on their *own* object runs
as **them** (the owner), not the visitor who triggered it — so it may write their object and reads its
own identity, while the visitor's authority never leaks in. That is exactly the founding
"code runs when others interact with your profile" example, finally real. The host bounds it
(synchronous, fire-and-observe so a hook failure never fails the trigger; a `MAX_HOOK_DEPTH` loop cap;
the registrant's quota). **Chat** rides the same SSE path: the `events:post` verb calls the gated
guest `event.publish` (both runners expose it) to publish say/emote/system to the room topic and a
private `page` to the recipient's own player topic — so the demo polls nothing. (`?event=deny`
withholds the capability; under process isolation the worker's publishes are captured and republished
by the parent — ADR-0030.)

## Host change 1: AIP-160 query on `GET /v1` (ADR-0029)

The single primitive a per-object world genuinely lacks is the ability to ask *"what is in this
room?"* A verb cannot enumerate objects, and `GET /v1` (ADR-0028) returned only paths and property
*counts*. So `GET /v1` was extended with **`filter=key=value`** (AIP-160) and **`read_mask=a,b`**
(AIP-161, returning the values) — completing an AIP alignment ADR-0011 already commits to. It is
additive, discovery-gated (`object-query`), and ACL-safe by construction: both refinements run over
the *same* per-property read-ACL filter the data plane applies, so they can never reveal a value
`GET /v1/<obj>` would withhold. See `spec/decisions/0029-object-collection-query.md`.

## Host change 2: lifecycle hooks + event subscriptions (ADR-0030)

To make movement and the reactive profile real (above), the host gained `on<Event>` lifecycle hooks
(fired under registrant authority), the gated `event.publish` capability, and SSE on the topic path —
implementing ADR-0014, additive, optional, discovery-gated (`lifecycle-hooks`/`event-subscriptions`),
and conformance-tested. See `spec/decisions/0030-lifecycle-hooks-and-events.md`. Everything else uses
the protocol exactly as it stood; both extensions complete alignments the spec already anticipated.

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
- **Registrant authority** (lifecycle hooks, ADR-0030): an `onLook` hook runs as the **hook's owner**,
  not the visitor who triggered it — so your reactive profile acts as you, and a visitor can never make
  it do what *they* couldn't. This generalizes runs-as-caller to runs-as-*initiator*.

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
                self-writes own location  ── the HOST then auto-publishes
                onLeave(moo/1001) + onEnter(moo/1002) and fires any room hooks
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
made tangible.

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
