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
| **@program panel** | **author a verb (JS or Python), then type its name** | `POST /v1/modules` |

## What this demonstrates about REST/ACT

- **Multiple verb types, used for what each is for.** Reads are `GET` *functions* (`moo/{id}:look`),
  mutations are `POST` *actions* (`moo/{id}:go`), and editing an object's data is a `PUT` to the noun
  itself (`describe` → `PUT /v1/moo/{id}`). The whole object graph is browsable as nouns.
- **Programming on the standard, two languages.** The `@program` panel uploads a sandboxed verb to
  `POST /v1/modules` — **JavaScript or Python** — bound to an object pattern. It is interpreted by the
  shared QuickJS / monty runner under fuel/epoch/memory limits with **no ambient authority** (`fetch`
  is undefined; no sockets, no filesystem), and runs as the player who wrote it. `examine` itself is a
  Python verb, running beside the JavaScript ones under identical rules.
- **Authorization to the spec.** Four host-enforced mechanisms: **ownership** (you may `PUT` only the
  objects you created — non-owner → 403), **role-gated writes/reads** (`role:wizard` ACLs on world
  config; a player can neither change `spawn` nor read the wizard's `secret`, and it is filtered from
  their `GET /v1` listing), and **verb exec policy** (`exec=owner` makes `recycle` wizard-only). Roles
  come from the JWT and thread through `compose` unchanged.
- **One small, documented spec extension.** Answering "what's in this room?" needs a query, so
  `GET /v1` gained an AIP-160 `filter=` + `read_mask=` — additive, ACL-safe, and the *only* host
  change (ADR-0029). See [`DESIGN.md`](DESIGN.md) for the full architecture and the three techniques
  that make a per-object design work within the host's compose/object constraints.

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
```

## Tests

```sh
moo-demo/scripts/moo-smoke.sh      # 27 black-box HTTP assertions (starts its own host, JS+Python)
npm i -D playwright                # once, for the browser e2e
node moo-demo/tests/moo-e2e.mjs    # multi-user browser e2e (host must be running — run.sh)
```

## Caveats (it's a demo)

- World state is last-writer-wins per property key; per-room event logs keep chatter from clobbering,
  but a burst of concurrent writes to the *same* object key can race. Fine for a demo, not a
  production MUD.
- A thing's `location` is writable by any player through `take`/`drop` (a verb writing its own bound
  object), which is MOO-appropriate but means anyone can move loose things. Names/descriptions are
  owner-gated; players are self-move-only.
- Real-time is short-poll on `events:feed`, not WebSocket push. MOO bytecode is not run; the core
  verbs are hand-ported. The import is a curated subset of LambdaCore.
- `moo-tokens.json` (pre-minted demo identities) is served openly for the identity switcher — **demo
  only**; never do that with real tokens.
```
