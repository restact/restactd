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
2. **A fixed `events` verb for the one shared effect.** Cross-cutting event logging goes through the
   single fixed-name `events:post` (bound to the `events` object, writing its own `log:<room>` keys —
   last-writer-wins *per key*, so chatter in different rooms never collides). `go`/`take`/`drop`
   reach it with `compose('events:post', …)` — an **exact** string, satisfying the allowlist.
3. **Parse, don't dispatch.** The command line is parsed by the `moo:parse` *function*, but the client
   then resolves nouns against the live graph (`GET /v1?filter=…`) and issues the real per-object
   REST/ACT call. Every mutation is a genuine `GET`/`PUT`/`POST` — the most RESTful framing — instead
   of a server-side compose to a dynamic route (which the exact-match rule forbids anyway).

## The one host change: AIP-160 query on `GET /v1` (ADR-0029)

The single primitive a per-object world genuinely lacks is the ability to ask *"what is in this
room?"* A verb cannot enumerate objects, and `GET /v1` (ADR-0028) returned only paths and property
*counts*. So `GET /v1` was extended with **`filter=key=value`** (AIP-160) and **`read_mask=a,b`**
(AIP-161, returning the values) — completing an AIP alignment ADR-0011 already commits to. It is
additive, discovery-gated (`object-query`), and ACL-safe by construction: both refinements run over
the *same* per-property read-ACL filter the data plane applies, so they can never reveal a value
`GET /v1/<obj>` would withhold. This is the **only** change to the host/spec; everything else uses the
protocol exactly as it stood. See `spec/decisions/0029-object-collection-query.md`.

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
                self-writes own location; compose("events:post", arrival/departure)
  client: GET /v1/moo/1002:look + GET /v1?filter=location=moo/1002   (render the new room)
poll: GET /v1/events:feed?input=moo/1002:<seq>     (others see "Ari arrives")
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
itself a plain REST noun — with ownership, roles, and exec policy all enforced by the host. The whole
world is just objects, verbs, and authorization, addressed over HTTP.
