# REST/ACT MOO

A small, multi-user, **LambdaMOO-style MOO that runs natively on [REST/ACT](../README.md)** — no
telnet, no MOO bytecode interpreter. It is built to use the protocol **as idiomatically as possible**:
every MOO object is a real REST/ACT object (a noun), every action is a real verb, and players can
**write new verbs from the browser — in JavaScript *or* Python —** while the world is running. It is a
playable demonstration that REST/ACT can host *untrusted, user-authored, capability-confined* logic as
a first-class part of a REST API, with **authorization enforced by the host**.

```
┌──────────── browser SPA (moo-demo/web/moo.html) ────────────┐
│  terminal · room/inventory sidebar · @program editor        │
│  parse → resolve nouns → issue the real per-object call      │
└───────────── HTTP (bearer = your identity) ─────────────────┘
   GET /v1/moo/{id}          read a noun      PUT  /v1/moo/{id}    edit a noun (describe)
   GET /v1/moo/{id}:look     function          POST /v1/moo/{id}:go action (self-write)
   GET /v1?filter=location=… object query (ADR-0029, the "what's in this room" primitive)
        ▼
┌──────────────── REST/ACT host (:8080) ──────────────────────┐
│  moo/{id} rooms·things·exits   moo/u/{subject} players       │
│  events  shared stream   registry  ids   meta  config       │
│  verbs: entity patterns (moo/{id}:look), run-as-caller       │
└─────────────────────────────────────────────────────────────┘
```

## Quick start

```sh
# from the repo root. Prereqs: build the two scripting runners once
#   ./scripts/build-js-runner.sh            (cargo-component; fetches a WASI SDK)
#   ./scripts/build-py-runner.sh            (cargo-component; pure-Rust monty)
moo-demo/scripts/run.sh                      # builds host if needed, seeds, serves
# → open http://127.0.0.1:8080/moo
```

`run.sh` fetches/imports LambdaCore if missing, transforms it into per-object records, launches the
host with the **JavaScript and Python** tiers, seeds the world + verbs over HTTP, and prints the URL.
Open a **second browser window** as another character to play together. Stop with `pkill -f restact-host`.

### Play

Pick a character (Wizard / Player 1 / Player 2 — each is a real minted bearer token; the wizard holds
the `wizard` role). Then type:

| command | what it does | REST/ACT call |
|---|---|---|
| `look` · `examine <thing>` | look / inspect (read-only *functions*) | `GET …:look` · `GET …:examine` (Python) |
| `go north` · `north` / `n` | move through an exit | `POST moo/u/<you>:go` (self-write) |
| `take <thing>` · `drop <thing>` · `inventory` | manipulate objects | `POST moo/{id}:take` · object query |
| `say hi` · `emote waves` · `page <who> …` | talk / pose / private message | `POST events:post` |
| `describe me as …` · `rename …` | edit an object you own | **`PUT /v1/moo/{id}`** |
| `create a brass lantern` · `dig east to The Vault` | build | `registry:allocate` + `PUT` |
| `who` | who's in the room | `GET /v1?filter=class=player` |
| `@show <verb>` | read a verb's code, policy & meta | `GET …:verb/{code,policy,meta}` |
| **@program panel** | **author a verb (JS or Python) — incl. an `onChange` reactive profile — then type its name** | `POST /v1/modules` |

## Why this matters (the philosophy)

A MOO is the original *"users program the running server"* system: in LambdaMOO (1990), any player
could write verbs that executed, server-side, for everyone. That is enormously powerful — a world
that its inhabitants extend while it runs — and historically enormously *unsafe* and *proprietary*:
the code ran with ambient authority, in a bespoke interpreter, on one vendor's server.

REST/ACT's thesis is that this capability can be made **safe, standard, and language-agnostic**:

- **Safe** — uploaded code is *untrusted by default*: capability-confined (no `fetch`, sockets, or
  filesystem unless granted), metered (fuel/epoch/memory), bounded under composition, and it
  *runs as the caller* — it can never do what the caller couldn't.
- **Standard** — there is no MOO protocol. A verb is a `GET`/`POST` at a URL; an object is a noun you
  `GET`/`PUT`; the server *describes itself* at `/.well-known/restact`. It's just REST, extended.
- **Language-agnostic** — JavaScript and Python verbs run side by side under identical rules.

The MOO is one instance of a broad pattern. The same primitives let **users extend any SaaS** with
their own logic, build **marketplaces of behaviors**, give **AI agents** a safe tool surface, make
**documents and profiles reactive** ("run my code when someone views this"). The MOO just makes the
pattern playable. See [`COVERAGE.md`](COVERAGE.md) for exactly which REST/ACT features it exercises.

## What this demonstrates about REST/ACT

- **Multiple verb types, used for what each is for.** Reads are `GET` *functions* (`moo/{id}:look`),
  mutations are `POST` *actions* (`moo/{id}:go`), and editing an object's data is a `PUT` to the noun
  itself (`describe` → `PUT /v1/moo/{id}`). The whole object graph is browsable as nouns.
- **The API describes itself.** The "Verbs" sidebar is rendered live from `/.well-known/restact` —
  route, kind, capability world, call graph, limits. Author a verb and it appears in the catalog;
  click one to `@show` its code, policy, and meta. A client adapts to whatever the server deploys.
- **Verbs are objects with properties.** `@program` *writes* a verb's code; `@show` *reads* its
  `code`/`policy`/`meta` off the management plane (ADR-0006) — the MOO `@list`/`@show`, on the standard.
- **Your code runs when your object changes.** The host stays general: it ships only the data-plane
  lifecycle hooks (`onCreate`/`onChange`/`onDelete`) + the gated `event.publish` capability. Movement
  presence is the demo's own doing — the `go` verb self-writes its `location` and **publishes**
  `onEnter`/`onLeave` on the rooms, **pushed to every client over Server-Sent Events** (no polling). A
  player can `@program` an `onChange` hook on their *own* object that runs **as them** (registrant
  authority) whenever it is written — the reactive-profile pattern (ADR-0039, implementing ADR-0014).
- **Programming on the standard, two languages.** The `@program` panel uploads a sandboxed verb to
  `POST /v1/modules` — **JavaScript or Python** — bound to an object pattern. It is interpreted by the
  shared QuickJS / monty runner under fuel/epoch/memory limits with **no ambient authority** (`fetch`
  is undefined; no sockets, no filesystem), and runs as the player who wrote it. `examine` itself is a
  Python verb, running beside the JavaScript ones under identical rules.
- **Safe concurrency, not a caveat.** `describe` reads the object's `ETag` and `PUT`s `If-Match`, so a
  simultaneous edit by someone else is a clean `412` ("look again, then retry") instead of a silent
  last-writer-wins clobber; `create`/`dig` carry an `Idempotency-Key` so a retry doesn't duplicate.
- **Authorization to the spec.** Host-enforced mechanisms: **ownership** (you may `PUT` only objects
  you created — non-owner → 403), **role-gated reads/writes** (`role:wizard` ACLs on world config; a
  player can neither change `spawn` nor read the wizard's `secret`, and it's filtered from their
  `GET /v1` listing), **verb exec policy** (`exec=owner` makes `recycle` wizard-only), and **registrant
  authority** (a hook runs as its owner, never the triggerer). Identity comes from the JWT and threads
  through `compose` unchanged.
- **Two small, documented spec extensions.** Answering "what's in this room?" added an AIP-160
  `filter=`/`read_mask=` to `GET /v1` (ADR-0029); making "your code runs when I visit" real added
  lifecycle hooks + SSE (ADR-0030). Both are additive, optional, discovery-gated, and conformance-tested.
  See [`DESIGN.md`](DESIGN.md) for the full architecture.

## Layout

```
moo-demo/
  core/            LambdaCore.db (downloaded, gitignored; provenance in core/README.md)
  tools/import-core.mjs   LambdaMOO DB v4 parser → seed/world.json
  tools/to-objects.mjs    transform the blob → per-object records (seed/objects.json)
  seed/objects.json  one record per MOO object (the idiomatic seed)
  verbs/           _lib.js helpers + one file per verb (JavaScript + examine.py)
  web/moo.html     the single-file SPA (served at /moo)
  scripts/         fetch-core.sh · run.sh · seed.sh · moo-smoke.sh
  tests/moo-e2e.mjs  multi-user Playwright e2e (two browser contexts)
  DESIGN.md        architecture; COVERAGE.md  every REST/ACT feature ↦ where it's used
```

## Tests

```sh
moo-demo/scripts/moo-smoke.sh      # 27 black-box HTTP assertions (starts its own host, JS+Python)
npm i -D playwright                # once, for the browser e2e
node moo-demo/tests/moo-e2e.mjs    # multi-user browser e2e (host must be running — run.sh)
```

## Caveats (it's a demo)

- World state is last-writer-wins per property key. The data plane now supports `ETag`/`If-Match`
  (`describe` uses it → `412` on a conflict), but most writes don't yet send it, so a burst of
  concurrent writes to the *same* key can still race. Fine for a demo, not a production MUD.
- A thing's `location` is writable by any player through `take`/`drop` (a verb writing its own bound
  object), which is MOO-appropriate but means anyone can move loose things. Names/descriptions are
  owner-gated; players are self-move-only.
- **Everything real-time is pushed over SSE, nothing is polled**: presence via the `go` verb's
  `event.publish` of `onEnter`/`onLeave`, and chat/system/page via the `events:post` verb's guest
  `event.publish` (the runner exposes it). Clients tail their room topic + their own player topic with
  `EventSource`. MOO
  bytecode is not run; the core verbs are hand-ported, and the import is a curated subset of LambdaCore.
- `moo-tokens.json` (pre-minted demo identities) is served openly for the identity switcher — **demo
  only**; never do that with real tokens.
```
