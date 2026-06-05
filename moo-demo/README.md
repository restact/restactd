# REST/ACT MOO

A small, multi-user, **LambdaMOO-style MOO that runs natively on [REST/ACT](../README.md)** —
no telnet, no MOO bytecode interpreter. The world is server-side object data; the commands are
**sandboxed JavaScript verbs** invoked over plain HTTP; and players can **write new verbs from the
browser** while the world is running. It's a playable demonstration that REST/ACT can host *untrusted,
user-authored, capability-confined* logic as a first-class part of a REST API.

```
┌──────────── browser SPA (moo-demo/web/moo.html) ────────────┐
│  terminal · room/inventory sidebar · @program editor        │
└───────────── HTTP (bearer = your identity) ─────────────────┘
        │ POST /v1/world:command      (parse + compose)
        │ GET  /v1/world:events       (poll room log)
        │ POST /v1/modules            (@program: author a verb)
        ▼
┌──────────────── REST/ACT host (:8080) ──────────────────────┐
│  world  ── one object holding the whole game graph ─────────│
│   props: objects · loc · players · log:<room> · next · gseq │
│  verbs  ── JavaScript, bound to `world`, run-as-caller ─────│
│   command → compose() → look/say/go/get/dig/create/…        │
└─────────────────────────────────────────────────────────────┘
```

## Quick start

```sh
# from the repo root. Prereqs: the JS runner must be built once
#   ./scripts/build-js-runner.sh           (cargo-component; fetches a WASI SDK)
moo-demo/scripts/run.sh                     # builds host if needed, seeds, serves
# → open http://127.0.0.1:8080/moo
```

`run.sh` fetches LambdaCore if missing, imports it, launches the host with the JavaScript tier,
seeds the world + verbs over HTTP, and prints the URL. Open a **second browser window** as another
character to play together. Stop with `pkill -f restact-host`.

### Play

Pick a character (Wizard / Player 1 / Player 2 — each is a real minted bearer token). Then type:

| command | what it does |
|---|---|
| `look` · `examine <thing>` | look around / inspect (read-only *functions*) |
| `go north` · just `north` / `n` | move through an exit |
| `say hi` · `'hi` · `emote waves` · `:waves` | talk / pose (broadcast to the room) |
| `get <thing>` · `drop <thing>` · `inventory`/`i` | manipulate objects |
| `dig east to The Vault` | carve a new room + two-way exit |
| `create a brass lantern` · `describe here as ...` | build & describe |
| `who` · `page <player> with <msg>` | roster / private message |
| **@program panel** | **author a brand-new verb, then type its name to run it** |

## What this demonstrates about REST/ACT

- **Verbs are the API.** `GET /v1/world:look` (a safe, cacheable *function*) and
  `POST /v1/world:say` (a side-effecting *action*) are ordinary REST/ACT verbs. The same world data
  is a plain noun: `GET`/`PUT /v1/world`.
- **Run-as-caller identity.** Every verb reads who invoked it via the ambient `identity` capability
  (`caller.subject()`), and that identity **threads through `compose()` unchanged** — so the parser
  can dispatch to sub-verbs that each independently know the actor.
- **Server-side object data (ADR-0023).** Verbs read/write the world graph through the gated `object`
  capability (`obj.get`/`obj.set`), ACL- and scope-aware. No external database.
- **Untrusted code, safely.** The headline `@program` feature lets *any* player upload JavaScript to
  `POST /v1/modules`. It is interpreted by the shared QuickJS runner under fuel/epoch/memory limits
  with **no ambient authority** — `fetch` is undefined, there are no sockets, no filesystem. Try to
  break out; you can't.

See [`DESIGN.md`](DESIGN.md) for the architecture and the one non-obvious constraint that shaped it.

## Layout

```
moo-demo/
  core/            LambdaCore.db (downloaded, gitignored; provenance in core/README.md)
  tools/import-core.mjs   LambdaMOO DB v4 parser → seed/world.json
  seed/world.json  imported core classes + a synthesized starter area
  verbs/           _lib.js (shared helpers) + one file per world verb (JavaScript)
  web/moo.html     the single-file SPA (served at /moo)
  scripts/         fetch-core.sh · run.sh · seed.sh · moo-smoke.sh
  tests/moo-e2e.mjs  multi-user Playwright e2e (two browser contexts)
```

## Tests

```sh
moo-demo/scripts/moo-smoke.sh      # ~21 black-box HTTP assertions (starts its own host)
node moo-demo/tests/moo-e2e.mjs    # multi-user browser e2e (needs Playwright; host must be running)
```

## Caveats (it's a demo)

- World state is last-writer-wins per property key; per-room logs keep chatter from clobbering, but a
  burst of concurrent builds on `objects`/`loc` can race. Fine for a demo, not a production MUD.
- `world.objects`/`loc` are **public-write** so players can build — meaning a player *could* corrupt
  the graph. Locking them to an owner ACL (per-property, ADR-0020) is the obvious hardening.
- Real-time is short-poll on `world:events`, not WebSocket push. Bytecode MOO programs are not run;
  the ~15 core verbs are hand-ported to JavaScript. The import is a curated subset of LambdaCore.
- `moo-tokens.json` (pre-minted demo identities) is served openly for the identity switcher — **demo
  only**; never do that with real tokens.
