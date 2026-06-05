# moo-demo — Session State / Handoff

**Last updated:** 2026-06-04 (session 2). Resume point for the REST/ACT MOO demo build.
**Branch:** `moo-demo` (created off `main`, currently checked out, no commits yet).

## ✅ STATUS: MVP COMPLETE (session 2) — all 7 phases done, all tests green
The demo is built and validated end-to-end. To run: `moo-demo/scripts/run.sh` → open
`http://127.0.0.1:8080/moo`. Tests: `moo-demo/scripts/moo-smoke.sh` (**21/21 pass**) and
`node moo-demo/tests/moo-e2e.mjs` (**7/7 multi-user browser checks pass**, needs Playwright +
a running host). NOT committed yet (awaiting user OK; CLAUDE.md says commit only when asked).
Local changes: new `moo-demo/` tree + `host/src/main.rs` (added `/moo`, `/moo.html`, `/moo-lib.js`,
`/moo-tokens.json` routes). Docs: `moo-demo/README.md` + `moo-demo/DESIGN.md`.

What works (verified): identity switch (Wizard/Player1/Player2 minted JWTs) → join → look, movement,
say/emote broadcast via per-room event log, get/drop/inventory, dig/create/describe, who/page, and
the **headline**: a player live-authors a JS verb in the SPA `@program` panel (POST /v1/modules) and
runs it by typing its name (SPA direct-invokes `world:<verb>` when the fixed parser doesn't know it).
Sandbox confirmed: uploaded `fetch` is undefined. Multiplayer confirmed across two browser contexts.

## ⚡ Progress since handoff (session 2) — BLOCKERS RESOLVED
- **JS runner BUILT** ✓ — `examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm`
  (937 KB). Host registers the `text/javascript` tier (`acceptedSourceLanguages` includes it).
- **LambdaCore RESOLVED** ✓ — fetched from `SevenEcks/LambdaMOO` GitHub mirror (v4, 2.3 MB) →
  `moo-demo/core/LambdaCore.db` (gitignored; provenance+sha in `core/README.md`; re-fetch with
  `moo-demo/scripts/fetch-core.sh`).
- **Phase 0 spike VALIDATED on the real host** ✓ — deployed JS `world:command`→`compose("world:probe")`
  by exact name works; `caller.subject()` reflects the minted bearer AND threads through compose
  unchanged; `obj.get/set` round-trips data set via `PUT /v1/world`; anonymous path works. The
  central-`world` architecture is confirmed end-to-end.
- **Phase 1 importer DONE** ✓ — `moo-demo/tools/import-core.mjs` parses LambdaMOO DB v4 (self-first
  propval ordering — verified against #0) → `moo-demo/seed/world.json`: 16 imported core objects
  (classes $root/$room/$exit/$thing/$container/$note/$player/$prog + first room #62 + 5 players) +
  6 SYNTHESIZED starter-area objects (Living Room #1001, Garden #1002, 2 exits, 2 things). world.json
  keys: `objects`,`loc`,`players`,`next`(1007),`spawn`(#1001),`firstRoom`(#62).
- **Running host:** started with `RESTACT_DATA_DIR=/tmp/moo-data RESTACT_JWT_SECRET=moo-demo-secret
  RESTACT_JS_RUNNER_WASM=…/js_runner.wasm` on :8080. JWT mint helper: see `scripts/auth-test.sh:32`.
- **Next:** Phase 2 — author the ~15 JS verbs (in progress).
**Approved plan:** `/Users/chris/.claude/plans/jiggly-sparking-crab.md` (read it — full phase plan + reference facts).
**To resume brainstorming/refinement:** run `/superpowers:brainstorming`; this file + the plan have all context.

---

## Goal (locked with user)

MVP, multi-user, LambdaMOO-style MOO running **natively on REST/ACT** (HTTP + WASM/JS verbs, no
telnet) with a polished SPA. Decisions:
1. **Download the real `LambdaCore-latest.db`**, parse its object graph to seed REST/ACT, and
   **hand-port ~15 essential core verbs to JavaScript**.
2. **Live in-browser verb authoring is the headline feature** (a player POSTing JS to `/v1/modules`).
3. **Core verbs are JavaScript** (`text/javascript` tier, no build step).
4. Multi-user "demo mode" with a **wizard** + **player1/player2** (minted HS256 JWTs).
5. Test with **curl** (smoke) + **Playwright** (e2e). Frontend via `/frontend-design:frontend-design`.

---

## CRITICAL technical finding (drives the whole architecture)

`compose.invoke(verb, input)` checks **`self.allowed_calls.contains(&verb)` — EXACT string match**
(`host/src/wasm_exec.rs:363`). Declared `calls` patterns like `moo/{id}:look` will **NOT** match a
concrete `moo/7:look`. Also, a verb with the `object` capability can only `obj.set` **its own bound
object** (`obj.getAt` is read-only on other objects) — so a single verb **cannot write multiple
objects**. These two facts kill the "per-object verb composes to dynamic per-object routes" design.

### Resulting architecture (DECIDED)

**One central `world` object holds the mutable game graph; command verbs are bound to it at
FIXED names; the parser composes to them by exact name.** This sidesteps both limits (all writes are
local to `world`; all compose targets are fixed strings).

`world` object data-plane properties (all string→string; object cap = 1024 keys / 1 MiB):
- `objects` — JSON map `id → {name, description, parent, owner, class, aliases, source, dest}` (static defs; written by @create/@dig/@describe).
- `loc` — JSON map `id → containerId` (location graph; contents = filter loc by container). Written by go/get/drop/create/dig.
- `players` — JSON map `subject → playerId` (+ online flags/timestamps).
- `log:<roomId>` — JSON ring buffer of recent events in that room (separate key per room so a `say`
  in room A doesn't clobber room B under last-writer-wins per-key merge). SPA polls these.
- `next` — next free object-id counter.

Keeping volatile per-room logs as their own keys minimizes concurrent-clobber (LWW is per-key).
`loc`/`objects` are lower-frequency; occasional clobber acceptable for a demo.

### Verbs (all bound to the single `world` object, JS)

- `world:command` (**action**) — parse the raw line; identify actor via `caller.subject()` →
  `players[sub]`; LambdaMOO-style parse (verb · dobjstr · prep · iobjstr; resolve `me`/`here`/room
  contents/inventory); **compose** to `world:<cmd>` with `{text,dobj,prep,iobj}`.
  Declares `calls=world:look,world:say,world:go,world:get,world:drop,world:dig,world:create,world:describe,world:who,world:page,world:emote,world:inventory,world:examine` (all FIXED → exact-match OK).
- `world:look` (**function**) — render current room (name, desc, contents, exits) or a target.
- `world:say`,`world:emote`,`world:go`,`world:get`,`world:drop`,`world:inventory`,`world:examine`,
  `world:create`,`world:dig`,`world:describe`,`world:who`,`world:page` (**actions/functions**) — each
  also directly invocable over HTTP (REST-native), e.g. `POST /v1/world:say`.
- `world:events` (**function**) — `GET /v1/world:events?input=<roomId>:<sinceSeq>` → new log entries
  for SPA polling (presence/real-time-ish).
- Principal threads through compose unchanged, so each subverb can independently call
  `caller.subject()` — no need to pass actor identity through the compose input.

Live authoring: players write NEW verbs (e.g. `world:dance` or `moo/{id}:x`) via `POST /v1/modules`;
the SPA invokes them directly over HTTP (the fixed-allowlist parser can't compose to unknown names,
which is fine — direct invoke shows the untrusted-upload sandbox just as well). Consider making
`world.objects`/`loc` write-ACL owner(wizard)-only so player verbs can READ world state but not
corrupt it unless granted.

### JS verb API (from the runner; confirmed in exploration)
Inside a `text/javascript` verb: `function invoke(input){...}` (input = UTF-8 string; return string or
object→auto-JSON). Globals: `obj.get(name)`, `obj.set(name,val)`, `obj.getAt(path,name)`;
`caller.subject()/isAnonymous()/roles()/scopes()/claim(name)`; `compose(verb,input)`; `log(msg)`.

### Deploy / invoke recipes
- Deploy JS verb: `POST /v1/modules?verb=<route>&kind=<function|action>&lang=text/javascript&calls=<a,b>&exec=<public|owner>` ; `Content-Type: text/javascript` ; body = source.
- Invoke: `GET /v1/<obj>:<verb>` (function) / `POST /v1/<obj>:<verb>` (action).
- Object noun: `GET/PUT /v1/<obj>` (PUT merges flat JSON of string→string).
- Mint demo JWT: copy the `mint()` helper from `scripts/auth-test.sh:32-40` (HS256 over `RESTACT_JWT_SECRET`).

---

## Environment state (IMPORTANT for resume)

- **No Docker.** Node `/opt/homebrew/bin/node`, npm, python3, `jq`, openssl, curl all present.
- **Rust was NOT installed; I installed it this session** via rustup → **rustc/cargo 1.96.0**.
  - ⚠️ **`cargo` is NOT on the default non-interactive PATH.** Every cargo command must be prefixed:
    `. "$HOME/.cargo/env" && cargo ...`
  - `rustup target add wasm32-wasip2` — **done**.
  - **Host builds & runs:** `cargo build -p restact-host` succeeded; `target/debug/restact-host`
    exists (~101 MB). It binds `127.0.0.1:8080`; needs ~3-4s to start. `GET /healthz` → `ok`;
    discovery shows `composition, object-data-access, caller-identity, data-plane`, etc.
  - **`cargo-component` is INSTALLED** — `cargo-component 0.21.1` (verify on resume with
    `. "$HOME/.cargo/env" && cargo component --version`). Required for the JS runner + wasm verbs.
  - **JS runner NOT yet built.** After cargo-component is ready:
    `. "$HOME/.cargo/env" && ./scripts/build-js-runner.sh` (fetches a WASI SDK + compiles QuickJS
    from C — slow, may be fragile). Produces
    `examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm`. Without it the host has **no JS
    tier** (`PUT text/javascript` → 415), so the MOO can't run. This is the next hard dependency.

### Run the host (once JS runner exists)
```sh
. "$HOME/.cargo/env"
pkill -f target/debug/restact-host 2>/dev/null   # only one instance allowed
RESTACT_DATA_DIR=/tmp/moo-data \
RESTACT_JWT_SECRET=moo-demo-secret \
RESTACT_JS_RUNNER_WASM=examples/js-runner/target/wasm32-wasip2/release/js_runner.wasm \
RESTACT_BIND=127.0.0.1:8080 \
  ./target/debug/restact-host &
sleep 4; curl -s localhost:8080/.well-known/restact | jq .service.acceptedSourceLanguages
# expect ["application/wasm","text/javascript"] once the runner is registered
```

---

## LambdaCore download — UNRESOLVED

`https://www.moo.mud.org/pub/MOO/LambdaCore-latest.db` returned a **318-byte HTML error page**, not
the DB (deleted it). Canonical source is `ftp://ftp.lambda.moo.mud.org/pub/MOO/LambdaCore-latest.db`
(ftp — curl `--ftp-method`/passive may be needed). **Try on resume:**
- `curl -sSL -o moo-demo/core/LambdaCore.db ftp://ftp.lambda.moo.mud.org/pub/MOO/LambdaCore-latest.db`
- SourceForge LambdaMOO files; or a GitHub mirror containing `LambdaCore.db` /
  `Minimal.db` (search `LambdaCore.db` on GitHub raw). Verify it's a real LambdaMOO DB: first line is
  a version header like `** LambdaMOO Database, Format Version N **` and it's many KB/MB, not HTML.
- Fallback: LambdaMOO ships `Minimal.db` (tiny: #0 system, #1 root, #2 wizard, #3 first room) — enough
  to seed a recognizable world if LambdaCore proves hard to fetch/parse. Note which was used in
  `moo-demo/core/README.md` (provenance + sha256). `moo-demo/core/` should be gitignored.

### Importer scope (Phase 1, `moo-demo/tools/import-core.mjs`, Node ESM)
Parse the LambdaMOO db v4 textual format: objects (`#N`, name, parent, location, contents, owner,
flags) + **string-valued** properties (description etc.; JSON-encode non-scalars; skip recycled
`#-1`). MVP scope = the class hierarchy (`$root`/`$room`/`$exit`/`$thing`/`$container`/`$note`/
`$player`/`$prog`/`$wizard`) + The First Room + a small starter area — **not** all ~200 objects.
Emit `moo-demo/seed/world.json` shaped for the central `world` object (the `objects`/`loc`/`players`/
`next` properties above), NOT N separate objects. Log imported-vs-skipped honestly.

---

## Task list (mirror of TaskCreate state)

- **#1 Phase 0 Spikes** — IN PROGRESS. Compose exact-match = CONFIRMED (by source read). Architecture
  decided (above). JS-data/identity round-trip + SPA-serving sub-spikes still pending the JS runner
  build. `site.rs` serving: assets come from `RESTACT_SITE_DIR` via a **fixed-filename safelist**
  (`site_asset`, `host/src/site.rs:24-39`) — need an additive entry + a route in
  `host/src/main.rs build_router` to serve `moo.html` (follow the existing `playground.html` wiring).
- **#2 Phase 1** Importer + fetch script — pending (Node; blocked only on getting a real DB).
- **#3 Phase 2** ~15 JS verbs — pending (can be authored now; test via Node sim, then real host).
- **#4 Phase 3** `seed.sh` (REST-native: PUT world.json, POST verbs, init players, mint tokens) — pending.
- **#5 Phase 4** SPA `web/moo.html` via frontend-design (terminal, identity switcher, room/inv
  sidebar, @program panel, objects browser; API client modeled on `site/play.js`) — pending.
- **#6 Phase 5** Host wiring (site.rs safelist + main.rs route) + `run.sh` + README/DESIGN — pending.
- **#7 Phase 6** `moo-smoke.sh` (curl) + Playwright e2e (MCP `mcp__plugin_playwright_playwright__*`,
  two browser contexts for multi-user) — pending.

## Recommended next steps on resume (in order)
1. `. "$HOME/.cargo/env"` then `./scripts/build-js-runner.sh` (cargo-component already installed) —
   this is the next hard dependency; the MOO can't run until the JS runner wasm exists.
2. Quick live spike with the JS runner: deploy a tiny `world:probe` JS verb + a parser declaring
   `calls=world:probe`, confirm compose-by-exact-name works and `caller.subject()` reflects a minted
   bearer. (Validates the architecture on the real host before writing 15 verbs.)
3. Resolve the LambdaCore download; write `import-core.mjs`; produce `seed/world.json`.
4. Author the verbs (Phase 2), seed.sh (Phase 3), SPA (Phase 4), wiring+docs (Phase 5), tests (Phase 6).

## Scope guardrails (already agreed; in plan)
Out of MVP: WebSocket push (use polling), running MOO bytecode (verbs hand-ported), full LambdaCore
import (curated subset), full MOO grammar (essential verbs), mail/news/help subsystems.
